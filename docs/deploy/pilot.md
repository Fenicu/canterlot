# Инструкция по развёртыванию пилота Canterlot

Настоящее руководство описывает архитектуру и шаги развёртывания пилотного контура Canterlot: хаба с базой данных PostgreSQL в изолированном контейнере Proxmox LXC, воркера на рабочей виртуальной машине владельца и единой точки входа на обратном прокси Caddy. Владельца проверяет сам хаб: страница входа PWA, пароль или ключ доступа, сеанс в cookie ([ADR-0005](../adr/0005-owner-sign-in.md)); Authelia и вход на прокси не нужны.

Все параметры конфигурации и команды CLI сопоставлены с исходным кодом проекта (`crates/canterlot-hub`, `crates/canterlot-worker`, `web`, `docs/design`).

Короткий путь установки из готовых архивов выпуска, со второй машиной и раннерами, — в [release-archives.md](release-archives.md); он ссылается на разделы этого руководства.

---

## 1. Схема архитектуры и используемые адреса

### 1.1. Таблица сетевых параметров и заполнителей

В руководстве используются следующие типовые значения (заменяются на фактические параметры инфраструктуры):

| Параметр | Значение в примере | Назначение |
|---|---|---|
| Адрес хаба (LXC) | `10.0.0.10` | Внутренний IP-адрес контейнера Proxmox LXC с хабом и PostgreSQL |
| Адрес хоста Caddy | `10.0.0.2` | Внутренний IP-адрес отдельного сервера Web/Edge с Caddy |
| Адрес машины воркера | `10.0.0.20` | Внутренний IP-адрес рабочей VM владельца с воркером и агентами |
| Публичное имя сайта | `chat.example.com` | Внешний HTTPS-домен для доступа к PWA и API |
| Внутреннее DNS-имя хаба | `hub.example.internal` | Доменное имя хаба для gRPC TLS (указано в сертификате SAN) |

### 1.2. Архитектурная схема

Размещение компонентов строго следует решениям [pilot.md](../design/pilot.md#2-размещение) (§2) и [ADR-0005](../adr/0005-owner-sign-in.md):

```
+-----------------------------------------------------------------------------------+
| Владелец: Браузер (Firefox Desktop / Chrome Samsung S25 Ultra)                    |
+-----------------------------------------------------------------------------------+
                                    | HTTPS / WSS
                                    v
+-----------------------------------------------------------------------------------+
| Сервер Web / Edge (Внешняя сеть / DMZ, IP: 10.0.0.2)                              |
|                                                                                   |
|  +-----------------------------------------------------------------------------+  |
|  | Caddy (Обратный прокси и раздача статики PWA)                                |  |
|  |                                                                             |  |
|  |  1. file_server: отдача SPA сборки web/build/ (try_files {path} /200.html)   |  |
|  |  2. Content-Security-Policy (хэши инлайн-скриптов из CANTERLOT_CSP)          |  |
|  |  3. route: зачистка Remote-*, X-Forwarded-*, X-Canterlot-Proxy,             |  |
|  |     X-Canterlot-Client-Ip (навсегда: правило отката ADR-0005)               |  |
|  |  4. входа на прокси нет: сеанс владельца проверяет хаб по cookie            |  |
|  |  5. reverse_proxy: проксирование @api (/api/* и /healthz) на порт хаба      |  |
|  |     + X-Canterlot-Proxy (секрет) и X-Canterlot-Client-Ip (адрес клиента)    |  |
|  +-----------------------------------------------------------------------------+  |
|                                                    | HTTP / WSS                   |
+----------------------------------------------------+------------------------------+
                                                     |
                         Внутренняя сеть (LAN / VLAN)|
                                                     v
+-----------------------------------------------------------------------------------+
| Proxmox LXC: Среда хаба Canterlot (IP: 10.0.0.10)                                 |
|                                                                                   |
|  +-----------------------------------------------------------------------------+  |
|  | nftables: порт 8080 только с 10.0.0.2, порт 7443 только с 10.0.0.20         |  |
|  +-----------------------------------------------------------------------------+  |
|  | canterlot-hub (systemd system service: canterlot-hub.service)               |  |
|  |                                                                             |  |
|  |  - HTTP API: 10.0.0.10:8080 (только для Caddy, проверка IP и секрета)       |  |
|  |  - gRPC TLS: 10.0.0.10:7443 (серверный TLS с SAN, bearer-токены машин)      |  |
|  |  - Вложения: локальный каталог data/attachments (staging / blobs)            |  |
|  +-----------------------------------------------------------------------------+  |
|           |                                       |                               |
|           v Unix сокет / TCP loopback             v Независимый том               |
|  +-----------------------------+     +-----------------------------------------+  |
|  | PostgreSQL 18 (Debian 13)   |     | Внешний манифест инсталляции:           |  |
|  | (БД canterlot, миграции SQL)|     | /etc/canterlot/manifest/installation.toml|  |
|  +-----------------------------+     | (ВНЕ набора снапшотов базы данных)      |  |
|                                      +-----------------------------------------+  |
+-----------------------------------------------------------------------------------+
                                                     ^
                         gRPC over TLS (Серверный TLS| без входящих портов у воркера)
                                                     |
+-----------------------------------------------------------------------------------+
| Proxmox VM: Рабочая станция владельца (IP: 10.0.0.20)                             |
|                                                                                   |
|  +-----------------------------------------------------------------------------+  |
|  | canterlot-worker (systemd user service: canterlot-worker.service)           |  |
|  |                                                                             |  |
|  |  - KillMode=process (сохранение сопровождающих процессов при рестарте)      |  |
|  |  - data_dir: ~/.local/state/canterlot-worker (права 0700)                   |  |
|  |  - Журнал управления (CJ) (0600); токен в token_file (0600)                 |  |
|  +-----------------------------------------------------------------------------+  |
|           |                                       |                               |
|           v Управление процессом                  v Управление процессом          |
|  +-----------------------------------+   +------------------------------------+   |
|  | canterlot-worker supervise        |   | canterlot-worker supervise         |   |
|  | (Отдельная сессия ОС via setsid)  |   | (Отдельная сессия ОС via setsid)   |   |
|  |  - Локальный журнал сессии (SJ)   |   |  - Локальный журнал сессии (SJ)    |   |
|  |  - Дочерний процесс: claude CLI   |   |  - Дочерний процесс: codex CLI     |   |
|  |  - Буферизация вывода при рестарте|   |  - Буферизация вывода при рестарте |   |
|  +-----------------------------------+   +------------------------------------+   |
+-----------------------------------------------------------------------------------+
```

---

## 2. Хаб в Proxmox LXC

Хаб и база данных PostgreSQL изолированы в выделенном контейнере Proxmox LXC ([docs/design/pilot.md#2-размещение](../design/pilot.md#2-размещение) §2). Подложка **Debian 13 (trixie)** и PostgreSQL 18 — выбор этого руководства, повторяющий тестовый контур проекта ([scripts/test-db.sh:21](../../scripts/test-db.sh#L21) использует образ `postgres:18.6-trixie`); контейнер рекомендуется создавать непривилегированным.

### 2.1. Пакеты ОС и установка PostgreSQL 18

Тестовый контур проекта ориентирован на PostgreSQL 18 ([scripts/test-db.sh:21](../../scripts/test-db.sh#L21) использует образ `postgres:18.6-trixie`). Внутри LXC настраивается официальный репозиторий PGDG (PostgreSQL Global Development Group):

```bash
apt-get update && apt-get install -y curl ca-certificates gnupg

# 1. Подключение ключа и репозитория PGDG
install -d /etc/apt/keyrings
curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc | gpg --dearmor -o /etc/apt/keyrings/postgresql.gpg
echo "deb [signed-by=/etc/apt/keyrings/postgresql.gpg] http://apt.postgresql.org/pub/repos/apt trixie-pgdg main" > /etc/apt/sources.list.d/pgdg.list

# 2. Установка пакетов хаба, PostgreSQL 18 и межсетевого экрана
apt-get update && apt-get install -y \
    postgresql-18 \
    openssl \
    ca-certificates \
    curl \
    jq \
    nftables
```

Бинарный файл `canterlot-hub` размещается в `/usr/local/bin/canterlot-hub` с правами `0755`.  
> **TODO**: В настоящее время централизованный deb-пакет отсутствует; бинарный файл собирается из исходников через `cargo build --release -p canterlot-hub` и копируется вручную.

### 2.2. Системный пользователь ОС и настройка PostgreSQL

Служба хаба выполняется от выделенной непривилегированной учётной записи ОС. Создаём системного пользователя:
```bash
useradd --system --home-dir /var/lib/canterlot --shell /usr/sbin/nologin canterlot
```

Затем создаём роль и базу данных в PostgreSQL, а строку подключения сохраняем в файл с правами `0600`. Пароль генерируется случайным (шестнадцатеричные символы не требуют экранирования в URL), передаётся в `psql` через стандартный ввод и не появляется ни в аргументах команд (`ps`), ни в журнале командного интерпретатора (`~/.bash_history`):
```bash
mkdir -p /etc/canterlot
( umask 077
  DB_PASS=$(openssl rand -hex 24)
  sudo -u postgres psql -c "CREATE ROLE canterlot LOGIN;"
  printf "ALTER ROLE canterlot PASSWORD '%s';\n" "$DB_PASS" | sudo -u postgres psql -q
  sudo -u postgres psql -c "CREATE DATABASE canterlot OWNER canterlot ENCODING 'UTF8' TEMPLATE template0;"
  printf 'postgres://canterlot:%s@127.0.0.1:5432/canterlot\n' "$DB_PASS" > /etc/canterlot/db.url
  chown canterlot:canterlot /etc/canterlot/db.url
)
```

> [!NOTE]
> Для локального подключения без пароля (`peer` через Unix-сокет) `canterlot adopt` принимает и строку `postgres://canterlot@localhost/canterlot?host=/var/run/postgresql` (либо `?host=/run/postgresql`). Authority обязан быть явным loopback TCP (`localhost`, `127.0.0.1` или `::1`), `host` — ровно один и указывать на стандартный каталог сокета; пароль в такой строке не допускается. Проверка источника идёт по этому сокету и сверяет `system_identifier` и oid базы с нативным кластером; если сверка невозможна, перенос отказывает до изменения конфигурации. Повторный `host`, `hostaddr`, удалённый authority, нестандартный или относительный путь не принимаются.

> [!IMPORTANT]
> База должна быть в кодировке UTF-8: `sudo -u postgres psql -d canterlot -Atc "SHOW server_encoding;"` печатает `UTF8`. Миграции используют ICU-сортировку `und-x-icu` (уникальный индекс имён групп, поиск сессий по названию), а в базе `SQL_ASCII` накат останавливается с ошибкой `collation "und-x-icu" for encoding "SQL_ASCII" does not exist`. Кластер, созданный пакетом PostgreSQL в минимальном контейнере без заданной локали, может получить кодировку `SQL_ASCII`, и `CREATE DATABASE` без `ENCODING` унаследует её из `template1`, поэтому кодировка и `template0` в команде выше заданы явно. Кодировку существующей базы не сменить: удалите пустую базу и создайте её заново с `ENCODING 'UTF8'`.

### 2.3. Межсетевой экран nftables на LXC хаба

Порт HTTP API (:8080) предназначен исключительно для обратного прокси Caddy, а порт gRPC (:7443) — только для рабочей машины воркера ([docs/design/pilot.md#2-размещение](../design/pilot.md#2-размещение) §2). На уровне ядра LXC сетевой трафик ограничивается через `nftables`.

Создаём конфигурацию `/etc/nftables.conf`:
```bash
cat <<'EOF' > /etc/nftables.conf
#!/usr/sbin/nft -f

flush ruleset

table inet filter {
    chain input {
        type filter hook input priority filter; policy accept;

        # Разрешаем локальный loopback и уже установленные сессии
        iif "lo" accept
        ct state established,related accept

        # HTTP API (порт 8080) принимается ТОЛЬКО с адреса хоста Caddy (10.0.0.2)
        ip saddr 10.0.0.2 tcp dport 8080 accept
        tcp dport 8080 drop

        # gRPC TLS (порт 7443) принимается ТОЛЬКО с адреса машины воркера (10.0.0.20)
        ip saddr 10.0.0.20 tcp dport 7443 accept
        tcp dport 7443 drop
    }
}
EOF

systemctl enable --now nftables
```

**Проверка изоляции портов**: выполните с машины воркера (`10.0.0.20`) или любого другого узла, отличного от Caddy:
```bash
# Порт 8080 обязан сбрасываться правилом drop
curl --connect-timeout 2 http://10.0.0.10:8080/readyz
# Ожидается: Operation timed out (пакеты отброшены)
```

### 2.4. Конфигурация `hub.toml`

Конфигурационный файл хаба располагается по пути `/etc/canterlot/hub.toml` (права `0600`, владелец `canterlot`). Все относительные пути внутри файла вычисляются относительно каталога, в котором лежит `hub.toml`.

Ниже приведён эталонный файл конфигурации со всеми таблицами, которые принимает структура `HubConfig` ([crates/canterlot-hub/src/config.rs](../../crates/canterlot-hub/src/config.rs)). Ссылок на строки кода здесь нет: они устаревают с каждой правкой, значения по умолчанию сверяйте с файлом:

```toml
# Корневые параметры хаба
database_url_file = "/etc/canterlot/db.url"
grpc_listen = "10.0.0.10:7443"                      # обязательное поле, без значения по умолчанию
tls_cert = "/etc/canterlot/tls/hub.crt"
tls_key = "/etc/canterlot/tls/hub.key"
manifest = "/etc/canterlot/manifest/installation.toml"

[timers]
handshake = "10s"
# degraded_after (15s), unavailable_after (30s)
# и command_stored_receipt (5s), app_probe_timeout (10s), app_probe_interval (30s)
# опущены — действуют значения по умолчанию из кода
http2_keepalive_interval = "30s"
http2_keepalive_timeout = "10s"
dispatch_sweep = "5s"

[http]
listen = "10.0.0.10:8080"                           # привязка к IP хаба в LXC; default в коде: 127.0.0.1:8080
trusted_proxies = ["10.0.0.2/32"]                   # IP отдельного хоста Caddy /32
owner_login = "owner"                               # логин владельца для входа по паролю
# user_header и logout_url устарели: хаб их принимает и не использует (предупреждение
# config_key_deprecated при старте); дошедший от прокси Remote-User только помечается
# заголовком ответа X-Canterlot-Proxy-Leak. Из нового файла их лучше убрать.
allowed_origins = ["https://chat.example.com"]
# max_json_body_bytes опущен — действует значение по умолчанию 524288 (512 KiB)
header_read_timeout = "10s"
body_read_timeout = "30s"
max_connections = 256
proxy_secret_file = "/etc/canterlot/proxy.secret"    # без секрета адрес клиента (X-Canterlot-Client-Ip) не принимается
multi_process = false                               # оставлен для совместимости: LISTEN/NOTIFY включён всегда

[http.ws]
max_connection_age = "30m"                          # принудительный реконнект для повторной аутентификации
max_subscriptions = 16
queue_messages = 64                                 # уменьшено против умолчания 256; диапазон 2..=256
queue_bytes = 65536                                 # уменьшено против умолчания 1048576; диапазон 4096..=1048576
delta_window = "25ms"                               # не более 25ms
poll_interval = "2s"
replay_limit = 300                                  # длиннее хвост со старым курсором заменяется снимком
stall_timeout = "15s"

[auth]
# origin = "https://chat.example.com"               # по умолчанию первый из allowed_origins: ссылки восстановления, WebAuthn
# rp_id = "chat.example.com"                        # по умолчанию хост origin

[auth.geoip]                                        # с релиза, где есть canterlot-hub geoip update
path = "/var/lib/canterlot/geoip/dbip-city-lite.mmdb" # база мест входа; выкат узнаёт путь у хаба (canterlot-hub geoip path)

[limits]
weekly_reserve_pct = 95                             # умолчание резерва как расход: 100 - значение = остаток, который владелец оставляет себе; действующее значение меняется в настройках PWA
snapshot_min_interval = "10m"
history_days = 90
default_resume_text = "Лимиты восстановлены, продолжай с того места, где остановился."
reset_grace = "20s"
verify_backoff = ["30s", "1m", "2m", "5m"]
poll_min_interval = "5m"
unknown_reset_retry = "30m"
reserve_exit_hysteresis_permille = 20
warn_pcts = [80, 90, 95]                            # устарело: принимается для старых файлов, больше не используется
stale_after = "35m"
unverified_wake_after = "20m"

[limits.poll_floor]
claude = "30m"
codex = "5m"

[activity]
stalled_generating = "30m"
stalled_tool = "30m"
tick = "15s"
debounce = "250ms"
idle_quiet = "5s"                                   # сколько сессия стоит в idle без событий, чтобы считаться устоявшейся (межсессионные итоги)

[scheduler]
max_pending_per_conversation = 50
retry_queue_full = "60s"
max_attempts = 20
idle_poll = "1s"

[attachments]
blob_dir = "/var/lib/canterlot/attachments"
max_concurrent_uploads = 4
max_media_bytes_per_machine = 0                 # общий объём медиа одной машины, байт; 0 выключен, включайте после оценки накопленного
gc_grace = "24h"
gc_interval = "1h"

[machines]
disk_warn_free_gb = 30
disk_critical_free_gb = 10
disk_warn_pct = 85                                 # устарело
metrics_stale_after = "90s"

[session_tools]                                     # пределы межсессионных инструментов, таблица необязательна
max_spawn_depth = 3
max_chain_depth = 8
pair_sends = 10
pair_window = "10m"
sender_sends = 30
sender_window = "10m"
parent_spawns = 10
spawn_window = "1h"
max_working_children = 6
spawn_stagger = "20s"
```

### 2.5. Секрет прокси и перенос на сервер Caddy

Секрет прокси создаётся отдельной командой (32 случайных байта в виде 64 шестнадцатеричных символов, без перевода строки):
```bash
( umask 077
  openssl rand -hex 32 | tr -d '\n' > /etc/canterlot/proxy.secret
  chmod 0600 /etc/canterlot/proxy.secret
  chown canterlot:canterlot /etc/canterlot/proxy.secret
)
```

**Перенос секрета на сервер Caddy (10.0.0.2)**:  
Секрет обязан быть перенесён на сервер Caddy без отображения его содержимого в терминале или сохранении в истории командной строки:
```bash
ssh root@10.0.0.2 "( umask 077; mkdir -p /etc/caddy/secrets; cat > /etc/caddy/secrets/canterlot-proxy && chown caddy:caddy /etc/caddy/secrets/canterlot-proxy && chmod 0600 /etc/caddy/secrets/canterlot-proxy )" < /etc/canterlot/proxy.secret
```
Файл `/etc/caddy/secrets/canterlot-proxy` на сервере Caddy содержит байт-в-байт тот же секрет, защищён правами `0600` и доступен исключительно пользователю `caddy`.

Если Caddy запущен в контейнере Docker, файл остаётся на хосте с правами `0600`, владельцем назначается UID, от которого работает процесс Caddy в контейнере, а в контейнер файл монтируется только для чтения по пути, указанному в директиве `{file.…}` Caddyfile (docs/http.md использует `/run/secrets/canterlot-proxy`). Путь в Caddyfile и путь монтирования должны совпадать.

### 2.6. Инициализация хаба (`canterlot-hub init`)

Команда инициализации ([crates/canterlot-hub/src/main.rs:30](../../crates/canterlot-hub/src/main.rs#L30)) выполняется **ровно один раз**:
```bash
mkdir -p /etc/canterlot/manifest /var/lib/canterlot/attachments
chown -R canterlot:canterlot /etc/canterlot /var/lib/canterlot

sudo -u canterlot canterlot-hub init --config /etc/canterlot/hub.toml
```

Команда:
1. Применяет миграции базы данных sqlx.
2. Вставляет строку владельца в `owners` со свежим UUID (`installation.rs:62-65`); логин `owner_login` задаётся только в HTTP-конфиге и служит логином входа по паролю. Пароля после `init` нет: первый вход — ссылка восстановления (§4.4).
3. Генерирует начальные UUID для `installation_id` и `restore_generation`.
4. Записывает внешний манифест `/etc/canterlot/manifest/installation.toml`.
5. Повторный запуск завершается ошибкой, если манифест или таблица инсталляции уже существуют.

### 2.7. Служба systemd для хаба

Создаётся системный юнит `/etc/systemd/system/canterlot-hub.service`:
```ini
[Unit]
Description=canterlot hub
Wants=network-online.target postgresql@18-main.service
After=network-online.target postgresql@18-main.service
StartLimitIntervalSec=10min
StartLimitBurst=10

[Service]
Type=simple
User=canterlot
Group=canterlot
WorkingDirectory=/var/lib/canterlot
ExecStart=/opt/canterlot/current/bin/canterlot-hub serve --config /etc/canterlot/hub.toml
Restart=on-failure
RestartSec=5s
TimeoutStopSec=30s
LimitNOFILE=65536
LimitCORE=0
UMask=0077
SyslogIdentifier=canterlot-hub
NoNewPrivileges=yes
CapabilityBoundingSet=
AmbientCapabilities=
ProtectSystem=strict
ReadWritePaths=/var/lib/canterlot
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
RemoveIPC=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallFilter=~@privileged

[Install]
WantedBy=multi-user.target
```

Активация и запуск:
```bash
systemctl daemon-reload
systemctl enable --now canterlot-hub
```

`ExecStart` указывает на ссылку `current` раскладки релизов (§11), которую переключает выкат. `serve` манифест только читает (пишет его один раз `canterlot-hub init`, §2.6, вне юнита), поэтому `/etc/canterlot` в `ReadWritePaths` не входит. `LimitCORE=0` обязателен: без него юнит наследует `LimitCORE=infinity`, и дамп памяти упавшего хаба унёс бы на диск звук диктовки и тексты сессий. На уже установленном хабе лимит добавляется отдельным файлом, основной юнит не правится:

```bash
install -d /etc/systemd/system/canterlot-hub.service.d
printf '[Service]\nLimitCORE=0\n' > /etc/systemd/system/canterlot-hub.service.d/limits.conf
systemctl daemon-reload
systemctl show canterlot-hub -p LimitCORE   # LimitCORE=0
```

Лимит действует с ближайшего рестарта хаба (его делает следующий выкат); перезапускать хаб ради него отдельно не нужно. Распознавание речи идёт в отдельном юните `canterlot-speech` (§12): этой песочнице нужны устройства NVIDIA и память с записью и исполнением, а `PrivateDevices=yes` и `MemoryDenyWriteExecute=yes` хаба их запрещают.

При старте `canterlot-hub serve` ([crates/canterlot-hub/src/main.rs:35](../../crates/canterlot-hub/src/main.rs#L35)) проверяет манифест, сверяет его с БД, применяет недостающие миграции под advisory lock, устанавливает panic hook и запускает gRPC и HTTP серверы.

---

## 3. Внутренний УЦ и TLS для gRPC

Канал связи между воркером и хабом защищён **серверным TLS** от внутреннего центра сертификации (УЦ) ([docs/design/pilot.md#2-размещение](../design/pilot.md#2-размещение) §2). Воркер проверяет сертификат хаба по доверенному корневому сертификату `ca.crt` и сверяет Subject Alternative Name (SAN). Обе стороны используют провайдер `aws-lc-rs` и первой предлагают гибридную постквантовую группу `X25519MLKEM768`; классические группы остаются запасными для старых клиентов. Для аутентификации воркер использует долгоживущий bearer-токен машины в gRPC-метаданных ([crates/canterlot-worker/src/session.rs:638-645](../../crates/canterlot-worker/src/session.rs#L638-L645)). Клиентские сертификаты в схеме пилота не применяются (это серверный TLS, а не mutual TLS).

> **TODO**: Автоматическая ротация сертификатов внутренним демоном (например, cert-manager / step-ca) не входит в состав пилота. Сертификаты генерируются через OpenSSL вручную на длительный срок.

### 3.1. Генерация корневого УЦ

На доверенном узле администрирования:
```bash
# 1. Приватный ключ УЦ (максимально защищённый)
openssl genrsa -out ca.key 4096
chmod 0600 ca.key

# 2. Самоподписанный сертификат УЦ на 10 лет
openssl req -x509 -new -nodes -key ca.key -sha256 -days 3650 \
    -out ca.crt -subj "/CN=Canterlot Pilot Internal CA"
```

### 3.2. Выпуск сертификата хаба с SAN

Сертификат хаба обязан содержать как DNS-имя, так и внутренний IP-адрес LXC:
```bash
# 1. Ключ сервера хаба
openssl genrsa -out hub.key 2048
chmod 0600 hub.key

# 2. Запрос на сертификат (CSR)
openssl req -new -key hub.key -out hub.csr -subj "/CN=hub.example.internal"

# 3. Файл расширений с SAN
cat <<'EOF' > hub.ext
authorityKeyIdentifier=keyid,issuer
basicConstraints=CA:FALSE
keyUsage = digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = @alt_names

[alt_names]
DNS.1 = hub.example.internal
IP.1 = 10.0.0.10
EOF

# 4. Подпись сертификата корневым УЦ
openssl x509 -req -in hub.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
    -out hub.crt -days 825 -sha256 -extfile hub.ext
```

### 3.3. Размещение сертификатов

1. **На хабе**:  
   Копируем `hub.crt` в `/etc/canterlot/tls/hub.crt`, а `hub.key` в `/etc/canterlot/tls/hub.key` (права `0600`, владелец `canterlot`). Пути указываются в `tls_cert` и `tls_key` файла `hub.toml`.
2. **На рабочей машине воркера**:  
   Копируем `ca.crt` в `~/.config/canterlot/ca.pem`. Путь к этому файлу указывается в поле `ca_cert` конфигурации воркера.

---

## 4. Блок сайта Caddy

Caddy выполняет функции внешнего TLS-терминатора, сервера статических файлов PWA и обратного прокси к хабу. Входа на прокси нет: статика PWA публична (без неё не показать страницу входа, данных в сборке нет), всё под `/api` хаб пускает только с сеансом ([ADR-0005](../adr/0005-owner-sign-in.md), [docs/http.md](../http.md#caddy)).

### 4.1. Сборка фронтенда PWA и генерация CSP

Перед запуском PWA собирается в статические файлы:
```bash
cd web
npm ci
npm run build
```

Скрипт `web/scripts/print-csp.mjs` вычисляет SHA-256 хеши инлайн-скриптов из `web/build/200.html` и генерирует заголовок Content-Security-Policy ([docs/pwa.md](../pwa.md#статическая-публикация)):
```bash
export CANTERLOT_CSP="$(node scripts/print-csp.mjs https://chat.example.com)"
```
Переменная `CANTERLOT_CSP` передаётся в окружение службы Caddy и подставляется директивой `header Content-Security-Policy "{$CANTERLOT_CSP}"`.

### 4.2. Конфигурация Caddyfile

Конфигурация сайта строго воспроизводит канонический блок из [docs/pwa.md](../pwa.md#статическая-публикация):

> [!IMPORTANT]
> Внутри `route` директивы выполняются в порядке записи: присланные клиентом заголовки вычищаются до проксирования, а `header_up` добавляет к запросу к хабу свои значения.
>
> Директивы `request_header -Remote-*`, `request_header -X-Forwarded-*`, `request_header -X-Canterlot-Proxy` и `request_header -X-Canterlot-Client-Ip` зачищают **семейства префиксов**: заголовки пользователя старого прокси (`Remote-User`, `Remote-Groups`, `Remote-Name`, `Remote-Email`), параметры прокси (`X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host`, `X-Forwarded-Uri`), секрет прокси и адрес клиента. Чистка `Remote-*` остаётся навсегда, хотя новый хаб `Remote-User` не читает: хаб 1.29 и старше верит ему от прокси с секретом, и откат без неё дал бы вход любому, кто пришлёт логин владельца (правило отката в §11.4).

```caddyfile
chat.example.com {
    route {
        # 1. Зачистка заголовков клиента (навсегда)
        request_header -Remote-*
        request_header -X-Forwarded-*
        request_header -X-Canterlot-Proxy
        request_header -X-Canterlot-Client-Ip

        # 2. Политика безопасности контента (значение из переменной CANTERLOT_CSP)
        header Content-Security-Policy "{$CANTERLOT_CSP}"

        # 3. Проксирование API, WebSocket и healthcheck на хаб; сеанс проверяет хаб
        @api path /api/* /healthz
        handle @api {
            # Сжатие ответов хаба; WebSocket-апгрейды Caddy не сжимает.
            encode zstd gzip
            reverse_proxy 10.0.0.10:8080 {
                header_up X-Canterlot-Proxy {file./etc/caddy/secrets/canterlot-proxy}
                header_up X-Canterlot-Client-Ip {remote_host}
            }
        }

        # 4. Переходный ответ для старых установок с Web Share Target
        @share {
            method POST
            path /_share
        }
        handle @share {
            redir * /share?error=sw_inactive 303
        }

        # 5. Раздача статики PWA без входа: manifest без кэширования
        handle {
            @fresh path /manifest.webmanifest
            header @fresh Cache-Control "no-cache"
            root * /var/www/canterlot/build
            try_files {path} /200.html
            file_server {
                precompressed zstd br gzip
            }
        }
    }
}
```

`{remote_host}` — адрес непосредственного собеседника Caddy (TCP-пир), его клиент подделать не может; так же написано в [docs/http.md](../http.md#caddy) и [docs/pwa.md](../pwa.md). `{client_ip}` здесь не годится: если в глобальных опциях Caddy есть `servers { trusted_proxies … }` (в docker-установках часто `static private_ranges`), Caddy вычисляет `{client_ip}` из `X-Forwarded-For` ещё до `request_header -X-Forwarded-*`, и клиент из доверенной сети (LAN, hairpin NAT, userland-proxy docker) выбирает себе любой адрес: корзину перебора, IP в списке сеансов и пуш о новой стране. Хаб этого не видит — заголовок приходит от Caddy вместе с секретом. `{client_ip}` уместен только когда перед Caddy стоит свой доверенный CDN или прокси и глобальный `trusted_proxies` перечисляет ровно его адреса. Без `header_up X-Canterlot-Client-Ip` (или без секрета прокси) хаб не знает адреса клиента: все попытки пароля попадают в одну корзину перебора, а список сеансов показывает «IP неизвестен».

`file_server { precompressed zstd br gzip }` отдаёт заранее сжатые соседние файлы `<name>.br`, `<name>.zst` и `<name>.gz`, которые создаёт `npm run build`; каталог статики переносится на сервер целиком, вместе с ними. `encode zstd gzip` внутри `@api` сжимает ответы хаба, но не трогает WebSocket-апгрейды.

В `redir` матчер `*` обязателен: единственный аргумент, начинающийся с `/`, Caddy читает как матчер пути, а не как адрес перехода (`redir /share?error=sw_inactive 303` даёт `302` с заголовком `Location: 303`).

### 4.3. Приёмка прокси скриптом `check-proxy.sh`

После каждого изменения Caddy обязателен запуск [scripts/check-proxy.sh](../../scripts/check-proxy.sh). Cookie владельца на диске ему не нужна:
```bash
EXPECTED_LOGIN=owner bash scripts/check-proxy.sh https://chat.example.com              # без сеанса
EXPECTED_LOGIN=owner bash scripts/check-proxy.sh https://chat.example.com --positive   # плюс вход и выход
```
Без флага скрипт проверяет:
- `GET /api/v1/me` без сеанса отвечает JSON `401 unauthenticated` самого хаба; `401` с `WWW-Authenticate` (вход Caddy), переход `3xx` или HTML — провал;
- поддельный `Remote-User` с логином владельца (отдельно и вместе с `X-Canterlot-Proxy`, `X-Canterlot-Client-Ip`, `X-Forwarded-For`) по-прежнему даёт `401`, и ни один ответ не несёт `X-Canterlot-Proxy-Leak`: так проверяется, что Caddy вычищает `Remote-*` (без этого откат хаба на 1.29 стал бы обходом входа);
- `GET /` отдаёт `200` и HTML (оболочка PWA публична).

`--positive` добавляет вход: по ssh `HUB_SSH` (умолчания хоста и путей — из `scripts/deploy/deploy.conf`, как у выката) на хосте хаба выпускается ссылка восстановления на 5 минут, скрипт входит по ней во временный jar в собственном каталоге `mktemp`, проверяет `/api/v1/me` (`owner_id`, `login`, `session_id`) и по `GET /api/v1/auth/sessions`, что у текущего сеанса есть адрес клиента (пустой адрес — нет `header_up X-Canterlot-Client-Ip` или не совпал секрет прокси), выходит (`POST /api/v1/auth/logout`) и удаляет jar с каталогом. Ссылка остаётся только в переменной скрипта и нигде не печатается. Вход создаёт сеанс, поэтому владельцу приходит push о входе; новая ссылка отменяет прежнюю неиспользованную, так что `--positive` запускается, когда владелец уже вошёл.

### 4.4. Вход владельца

Вход проверяет сам хаб ([docs/http.md](../http.md#вход-и-сеансы), [ADR-0005](../adr/0005-owner-sign-in.md)): страница входа PWA, пароль `owner_login` или ключ доступа, сеанс в cookie `__Host-canterlot_session`. Первый вход и вход без своих устройств — ссылка восстановления на хосте хаба:
```bash
sudo -u canterlot canterlot-hub auth recovery-link --config /etc/canterlot/hub.toml --push
```
С `--push` ссылка уходит только в Gotify владельца, а команда печатает `sent`. Без `--push` ссылка печатается в терминал: так её запускает только сам владелец в своём ssh. Агент или делегат ссылку не печатает и не пересылает: она не должна попасть ни в один транскрипт и журнал. Ссылка живёт 10 минут (`--minutes`, до 60), открывается один раз, новая отменяет прежнюю; после входа сразу задайте пароль или ключ доступа. Остальные команды: `auth sessions` (живые сеансы), `auth revoke-all` (завершить все), `auth set-password`.

Место входа в списке сеансов берётся из базы DB-IP City Lite (`[auth.geoip].path`). Её скачивает `canterlot-hub geoip update --config /etc/canterlot/hub.toml`; выкат (§11.4) запускает команду сам, когда файла нет или он старше 35 дней. Без базы место просто пустое.

---

## 5. Сопряжение машины (Pairing)

Сопряжение воркера на рабочей VM с центральным хабом выполняется через CLI-команду `canterlot-hub machine add` ([crates/canterlot-hub/src/main.rs:42](../../crates/canterlot-hub/src/main.rs#L42)).

### 5.1. Добавление машины

Выполните на хабе:
```bash
sudo -u canterlot canterlot-hub machine add \
    --config /etc/canterlot/hub.toml \
    --name workstation
```

Команда возвращает в stdout ровно четыре строки:
```text
machine_id=019a1b10-0000-7000-8000-000000000001
installation_id=019a1b10-0000-7000-8000-000000000002
restore_generation=019a1b10-0000-7000-8000-000000000003
token=dGhpcy1pcy1hLXRlc3QtdG9rZW4...
```

### 5.2. Перенос параметров на воркер

1. Значения `machine_id`, `installation_id` и `restore_generation` вписываются в файл `worker.toml`.
2. Значение `token` сохраняется в отдельный защищённый файл `token_file` на машине воркера:
   ```bash
   mkdir -p ~/.config/canterlot
   echo -n "dGhpcy1pcy1hLXRlc3QtdG9rZW4..." > ~/.config/canterlot/token
   chmod 0600 ~/.config/canterlot/token
   ```
   > [!IMPORTANT]
   > Токен выводится только один раз. Хаб сохраняет в PostgreSQL исключительно SHA-256 хеш токена. Прочитать токен повторно невозможно.

### 5.3. Ротация и отзыв токена машины

- **Ротация токена** ([crates/canterlot-hub/src/main.rs:48](../../crates/canterlot-hub/src/main.rs#L48)):
  ```bash
  canterlot-hub machine rotate-token \
      --config /etc/canterlot/hub.toml \
      --machine-id 019a1b10-0000-7000-8000-000000000001
  ```
  Выводит новый `token=...`. Старый сеанс gRPC разрывается. Новый токен записывается в `token_file`, после чего воркер перезапускается.  
  Если локальное состояние на воркере было намеренно удалено, используется флаг `--reset-local-state`. Для разблокировки отозванной машины используется флаг `--reactivate`.

- **Отзыв машины** ([crates/canterlot-hub/src/main.rs:58](../../crates/canterlot-hub/src/main.rs#L58)):
  ```bash
  canterlot-hub machine revoke \
      --config /etc/canterlot/hub.toml \
      --machine-id 019a1b10-0000-7000-8000-000000000001
  ```
  Немедленно закрывает соединение воркера с ошибкой `Unauthenticated` и блокирует приём любых команд и фактов.

### 5.4. Код привязки

Вместо переноса `machine_id`, `installation_id`, `restore_generation` и токена руками хаб
выдаёт одноразовый код. Нужны `tls_ca` и, для PWA, `[enroll] grpc_endpoint` в `hub.toml`
([configuration.md](../configuration.md)). Выполните на хабе:
```bash
sudo -u canterlot canterlot-hub machine join-code \
    --config /etc/canterlot/hub.toml \
    --name workstation
```

`--endpoint hub.example.internal:7443` перекрывает `[enroll] grpc_endpoint`. Команда печатает
четыре строки:
```text
machine_id=019a1b10-0000-7000-8000-000000000001
code=0ABC-DEFG-HJKM-NPQR-STVW-XYZ1-23
expires_at=2026-01-01T12:15:00Z
command=curl -fsSL https://github.com/Fenicu/canterlot/releases/latest/download/install.sh | bash -s -- join --hub hub.example.internal:7443 --pin sha256:<hex>
```

`command` выполняется на новой машине, код вводится, когда его спросят; в саму команду код не
входит. Машина появляется на хабе сразу и «ожидает подключения»: код годится один раз и
15 минут, а машина перестаёт ждать на первом принятом рукопожатии воркера. Если ответ обмена
потерялся, «Новый код» в PWA (`POST /api/v1/machines/{id}/join-code`) выдаёт новый код той же
машины, а прежний код и токен перестают действовать. «Отозвать» удаляет ожидающую машину.
`machine add` работает как раньше.

---

## 6. Воркер на рабочей VM владельца

Воркер исполняется непосредственно на рабочей машине/виртуальной машине владельца от имени обычной пользовательской учётной записи (не root!).

### 6.1. Разрешение сетевого имени хаба

Чтобы воркер успешно подключался к хабу по защищённому имени из сертификата SAN ([crates/canterlot-worker/src/session.rs:643-645](../../crates/canterlot-worker/src/session.rs#L643-L645)), на рабочей машине настраивается разрешение DNS или добавляется статическая запись в `/etc/hosts`:
```bash
echo "10.0.0.10 hub.example.internal" | sudo tee -a /etc/hosts
```
Проверка разрешения имени:
```bash
getent hosts hub.example.internal
# Ожидается вывод: 10.0.0.10 hub.example.internal
```

### 6.2. Конфигурация `worker.toml`

Конфигурационный файл располагается по пути `~/.config/canterlot/worker.toml`.

Полный набор полей, которые принимает структура `WorkerConfig` ([crates/canterlot-worker/src/config.rs](../../crates/canterlot-worker/src/config.rs)), кроме таблиц адаптеров (о них ниже):

```toml
# Корневые параметры соединения и инсталляции
hub_url = "https://hub.example.internal:7443"
ca_cert = "/home/user/.config/canterlot/ca.pem"
token_file = "/home/user/.config/canterlot/token"    # права 0600
machine_id = "019a1b10-0000-7000-8000-000000000001"
installation_id = "019a1b10-0000-7000-8000-000000000002"
restore_generation = "019a1b10-0000-7000-8000-000000000003"
data_dir = "/home/user/.local/state/canterlot-worker" # права 0700
shutdown_inhibit = true # остановка сессий перед выключением машины, §6.4.1; по умолчанию false

[timers]
handshake = "10s"
http2_keepalive_interval = "30s"
http2_keepalive_timeout = "10s"
heartbeat = "5s"
heartbeat_ack = "5s"
range_ack = "10s"
backoff_min = "250ms"
backoff_max = "30s"
backoff_reset_after = "30s"

[execution]
# Корни рабочих каталогов; ["/"] разрешает любой абсолютный путь, как решил владелец.
allowed_workdir_roots = ["/"]
supervisor_exe = "/usr/local/bin/canterlot-worker"  # current_exe по умолчанию
spawn_timeout = "10s"
# build_jobs = 6                                    # CARGO_BUILD_JOBS для сессий; без ключа — от числа ядер и слотов
agent_nice = 10                                     # nice агентских CLI и их потомков; 0 — не понижать
# Серверы MCP владельца, которые получают делегаты (D24); только на чтение, nanokvm никогда.
delegate_mcp_servers = ["context7"]

[execution.supervisor]
attach_wait = "30s"
ready_deadline = "30s"
transmit_deadline = "10s"
cli_version_probe = "5s"
stop_grace = "5s"
stop_retry = "2s"

[machine]
metrics_interval = "30s"
# codexbar_path = "/home/user/.local/bin/codexbar"  # без значения: PATH, затем ~/.local/bin
limits_poll_interval = "15m"                        # меньше 15 минут поднимается до 15

[attachments]
fetch_parallelism = 2                               # 1 или 2
fetch_retry = "2s"
fetch_attempts = 5
fetch_backoff_cap = "30s"
```

Таблицы адаптеров `[claude_code]`, `[codex]` (в том числе `[codex].home_dir`), необязательная `[opencode]` (без неё OpenCode не показывается и не запускается; вход в отдельную базу canterlot описан в docs/configuration.md) и `[pi]` (без неё Pi не показывается и не запускается) показаны в примере `worker.toml` в [docs/configuration.md](../configuration.md). Раздел `[[instruction_profiles]]` из конфигурации воркера удалён: с ним воркер не запустится, потому что пресеты инструкций хранит хаб и редактируются они в PWA ([docs/design/pilot.md#4-создание-сессии-и-пресеты-инструкций](../design/pilot.md#4-создание-сессии-и-пресеты-инструкций)).

### 6.3. Права доступа к файлам и каталогам

- `token_file`: обязательно права `0600` (`chmod 600 ~/.config/canterlot/token`).
- `data_dir`: создаётся воркером автоматически с правами `0700`.
- Все каталоги исполнений `data_dir/executions/<id>` имеют права `0700`, а сокеты IPC и `spec.toml` — `0600`; файл `instructions.md` с текстом пресета внутри каталога исполнения — `0600`.
- `CODEX_HOME` canterlot (`[codex].home_dir`, по умолчанию `data_dir/codex-home`) нужен пресетам, кроме «Как у владельца»: воркер сам создаёт его с правами `0700`, наполняет символическими ссылками на записи `~/.codex` и собственным `AGENTS.md`, а путь внутри `/tmp`, `/var/tmp` или домашнего каталога Codex владельца отвергает.

### 6.4. Пользовательский юнит systemd и выживание процессов

Воркер настраивается как пользовательская служба systemd (`systemd --user`).  
Файл: `~/.config/systemd/user/canterlot-worker.service`:

```ini
[Unit]
Description=Canterlot Execution Worker
After=default.target

[Service]
Type=notify
NotifyAccess=main
WorkingDirectory=%h
ExecStart=/usr/local/bin/canterlot-worker run --config %h/.config/canterlot/worker.toml
Restart=always
RestartSec=3s
TimeoutStartSec=5min
WatchdogSec=180

# КРИТИЧЕСКИ ВАЖНО ДЛЯ ВЫЖИВАНИЯ ИСПОЛНЕНИЙ:
KillMode=process

# Подcgroup агентов внутри cgroup службы: свои memory.high и memory.max.
# systemd 254 или новее: DelegateSubgroup=control кладёт главный процесс
# в <unit>/control и оставляет остальное поддерево воркеру.
Delegate=memory pids
DelegateSubgroup=control

# Убитый в agents процесс не останавливает службу.
OOMPolicy=continue

# Защита от переполнения дескрипторов
LimitNOFILE=65536

[Install]
WantedBy=default.target
```

`Type=notify` выбран вместо `Type=simple`: служба считается запущенной только после `READY=1`, когда воркер открыл хранилище и прошёл стартовую проверку. `NotifyAccess=main` разрешает уведомления только главному процессу — их и шлёт главный цикл сессии. Тот же цикл отправляет `WATCHDOG=1` не реже раза в 45 секунд (`WatchdogSec=180`); отдельного таймера нет, поэтому зависший цикл перестаёт пинговать, и systemd перезапускает службу. Три минуты вместо одной нужны из-за перегрузки, а не ради мягкости сторожа: когда машина уходит в своп под десятками сборок, главный цикл может не поворачиваться минуту и больше без всякой ошибки в коде, и сторож убивал бы исправную службу вместе со всеми сопровождениями. Настоящий зависший цикл по-прежнему убивается, только теперь перед этим в журнале остаются строки `worker_loop_lag` с длительностью каждого медленного поворота и памятью cgroup юнита, так что причина видна до перезапуска. Если цикл не поворачивался дольше десяти секунд, ту же строку пишет отдельный поток-наблюдатель — ещё до того, как цикл вернётся; сторож он не пингует, поэтому зависание всё равно доходит до systemd. Намеренные паузы — переподключение, ожидание диска и попытка соединения с хабом — задержкой не считаются: цикл записывает ожидаемый срок пробуждения, и наблюдатель говорит, только если цикл не вернулся к этому сроку с запасом в пять секунд. Эпизод закрывает только закончившийся быстрый поворот, поэтому череда медленных поворотов даёт одну строку, а не качели «задержка/восстановление». `TimeoutStartSec=5min` даёт запас на старт: до `READY=1` воркер может ждать освобождения хранилища после сбоя записи. `Restart=always` уже покрывает `on-failure` и дополнительно поднимает воркер после штатного выхода. `KillMode=process` не меняется: сопровождения и агентские CLI переживают перезапуск воркера. Без `NOTIFY_SOCKET` (тесты, ручной запуск) уведомления — no-op.

Выкладка не переписывает юнит уже работающей установки. `WatchdogSec=180` вносят в `~/.config/systemd/user/canterlot-worker.service` вручную (замените строку `WatchdogSec=60`), затем `systemctl --user daemon-reload` и `systemctl --user restart canterlot-worker`. Перезапуск не трогает сопровождения и агентские CLI (`KillMode=process`), поэтому сессии продолжаются.

#### Механизм `KillMode=process` и выживание процессов сопровождения

По умолчанию systemd при остановке или перезапуске службы уничтожает всю группу cgroup (`KillMode=control-group`), посылая SIGKILL всем потомкам процесса.  
Директива `KillMode=process` предписывает systemd посылать сигнал SIGTERM **исключительно** основному процессу воркера (`Worker`).

1. При запуске каждого агентского исполнения воркер стартует изолированный процесс сопровождения `canterlot-worker supervise` ([crates/canterlot-worker/src/supervisor/run.rs:218-223](../../crates/canterlot-worker/src/supervisor/run.rs#L218-L223)), который сразу создаёт новую сессию операционной системы через `setsid`.
2. Внутри новой сессии процесс сопровождения запускает дочерний CLI харнесса (`claude`, `codex`, `opencode serve` или `pi` через node-загрузчик canterlot).
3. При перезапуске воркера (`systemctl --user restart canterlot-worker`):
   - Главный процесс воркера корректно завершается.
   - Процессы сопровождения и CLI продолжают выполняться без сбоев.
   - Весь вывод CLI и промежуточные события буферизуются процессом сопровождения в локальный сессионный журнал на диске: `data_dir/executions/<execution_id>/sj/` (`SJ`, [crates/canterlot-worker/src/supervisor/sj.rs:33-38](../../crates/canterlot-worker/src/supervisor/sj.rs#L33-L38)).
4. При старте нового экземпляра воркер сканирует каталог `data_dir/executions/`, находит живые процессы сопровождения, подключается к их IPC Unix-сокетам (`attach`), сверяет состояние и передаёт накопленные факты в хаб. Агентское исполнение не прерывается.

#### Подcgroup агентов и пределы памяти

Нужен systemd 254 или новее: раньше `DelegateSubgroup=` нет. С `Delegate=memory pids` и `DelegateSubgroup=control` systemd сам запускает главный процесс службы в `<unit>/control`, а остальное поддерево отдаёт воркеру. `control` — это лист самого воркера и его служебных команд (`git`, `rsync`, пробы). Воркер в нём ничего не меняет: не перевозит туда свой pid, не пишет в `control/cgroup.procs` и не включает в `control` контроллеры — иначе новый главный процесс при перезапуске некуда было бы посадить, и systemd падал бы с `EBUSY`.

Рядом воркер заводит `agents` — сопровождения, хранители задач на месте и всё, что они запускают, включая сборки. Корень раскладки — родитель `control`, то есть cgroup юнита. В его `cgroup.subtree_control` воркер включает `memory` и, если он доступен, `pids`; в `agents` ставит `memory.high` и `memory.max`. Включить контроллеры можно только пока в корне нет процессов, а `DelegateSubgroup=control` как раз оставляет корень пустым: главный процесс живёт в `control`.

Изоляция включается только в этом положении. Если воркер запущен прямо в cgroup юнита, в scope, в контейнере или на cgroup v1, он не пишет ни одного файла cgroupfs, пишет одну строку `cgroup_isolation_unavailable` с причиной и работает как раньше. Права записи на `cgroup.procs` и `cgroup.subtree_control` доказательством делегирования не считаются: в пользовательском юните эти файлы и так принадлежат пользователю. Признак — сам запуск внутри `<unit>/control`: не делегированный юнит не кладёт туда главный процесс.

Пределы `agents` задают `[machine].agents_memory_high_percent` (по умолчанию 75) и `[machine].agents_memory_max_percent` (по умолчанию 90) — проценты `MemTotal` на момент старта. `memory.high` заставляет ядро сначала тормозить и вытеснять страницы агентских сборок, `memory.max` — жёсткая граница: процесс, который её перебирает, ядро убивает (OOM) вместо того, чтобы увести в своп страницы воркера и остановить главный цикл. Предел один на всех: в `agents` живут сопровождения, хранители задач и сборки всех сессий, поэтому под OOM ядро вправе выбрать любую подходящую жертву, в том числе сопровождение другой сессии владельца, — не обязательно ту сборку, которая перебирает память. Если убито сопровождение, владелец видит `owner_lost`, пока живы потомки, а когда группа подтверждённо опустела — `failed / supervisor_died`; последний вывод такой сессии может не сохраниться, о чём предупреждает интерфейс. `OOMPolicy=continue` оставляет службу и остальные сессии работать.

При старте воркер сравнивает уже записанные `memory.high` и `memory.max` с нужными (в страницах, как их хранит ядро) и пишет только отличающиеся. Поэтому перезапуск с теми же процентами не трогает действующие пределы: повторная запись `memory.high` при использовании выше него заставила бы ядро синхронно вытеснять агентские страницы ещё до `READY=1` и могла бы растянуть старт за `TimeoutStartSec`. Понижение предела — отдельное решение: если `memory.max` опустить ниже текущего использования, ядро сразу запустит возврат памяти и может убить процесс в `agents` (OOM), если вернуть её не удаётся; понижение `memory.high` тоже вызывает синхронный возврат у агентов. Поднимать пределы безопасно.

В `agents` процессы попадают сами: сопровождение и хранитель задачи первым действием пишут свой pid в `agents/cgroup.procs`, до запуска CLI и оболочки. Воркер не успел бы сделать это после `spawn` — между возвратом `spawn` и записью ребёнок уже завёл бы своих детей, и те остались бы в cgroup воркера. Переменную с путём воркер передаёт при запуске (`CANTERLOT_CGROUP_AGENTS`); процесс сверяет её со своей cgroup: это должен быть ровно `agents/cgroup.procs` рядом с его `control`, иначе файл не открывается вовсе. Чужой каталог с теми же именами файлов не подойдёт.

При перезапуске воркера (`KillMode=process`) сопровождения в `agents` продолжают работать. systemd запускает новый главный процесс снова в `<unit>/control`; корень остаётся без процессов, поэтому включённые контроллеры и пределы `agents` переживают перезапуск. Новый воркер находит готовую раскладку, переиспользует `agents` с его процессами и не переписывает совпадающие пределы, никого не перевозя.

Выкладка юнит не переписывает. На действующей установке: добавьте в `~/.config/systemd/user/canterlot-worker.service` в раздел `[Service]` строки `Delegate=memory pids`, `DelegateSubgroup=control` и `OOMPolicy=continue` (и `WatchdogSec=180`, если его ещё нет), затем `systemctl --user daemon-reload` и `systemctl --user restart canterlot-worker`. Проверка: `systemd-cgls --user-unit canterlot-worker` показывает `control` с главным процессом и `agents` с сопровождениями, а `cat /proc/<pid воркера>/cgroup` заканчивается на `/canterlot-worker.service/control`. Отдельно проверьте, что в `control` не осталось чужих процессов:

```bash
cgroup=$(systemctl --user show -p ControlGroup --value canterlot-worker.service)
main=$(systemctl --user show -p MainPID --value canterlot-worker.service)
grep -vx "$main" "/sys/fs/cgroup${cgroup}/control/cgroup.procs" || true
```

После перезапуска с включённой изоляцией команда ничего не печатает: процессы в `control` — это сессии, начатые во время отката (см. ниже). Перезапуск не трогает сопровождения и агентские CLI, поэтому сессии продолжаются.

На старом юните без `DelegateSubgroup=` не меняется ничего: воркер не заводит подcgroup, не пишет в cgroupfs и пишет одну строку `cgroup_isolation_unavailable`, а сразу после добавления строк в юнит изоляция включается с первого же запуска. Если в момент первого запуска в cgroup юнита ещё живут сопровождения прежнего выпуска, воркер пишет ту же строку с причиной «the unit cgroup still has processes» и включает изоляцию со следующего перезапуска, когда они выйдут.

Изоляция покрывает только сессии, запущенные после старта, который увидел пустой корень. Сессии, запущенные во время отката (старый юнит, занятый корень, cgroup v1), наследуют `control` и остаются там до своего конца: сами они в `agents` не переезжают, и следующий перезапуск их не переносит. Если корень так и не опустеет, воркер продолжает работать, и прежняя уязвимость к перегрузке сохраняется. Причину отката называет поле `reason` строки `cgroup_isolation_unavailable`: `not a cgroup v2 hierarchy`, `the worker was not started in the control sub-cgroup of a service unit`, `the unit cgroup still has processes`, `the memory controller is not available to the unit cgroup` или ошибка cgroupfs.

#### 6.4.1. Выключение и перезагрузка машины

При выключении systemd посылает воркеру SIGTERM, а остаток группы `user@.service` (`KillMode=mixed`) получает SIGKILL, как только менеджер пользователя завершился: сопровождения и CLI умирают без итога, и после загрузки их исполнения становятся `machine_rebooted`.

С `shutdown_inhibit = true` в `worker.toml` воркер держит у systemd-logind задержку выключения (`Inhibit("shutdown", "canterlot", …, "delay")`). Сигнал `PrepareForShutdown(true)` приходит раньше, чем systemd начинает останавливать службы, поэтому воркер ещё жив: он рассылает живым сопровождениям остановку с итогом `machine_shutdown` и придерживает новые старты до следующей загрузки. Сопровождение ждёт CLI не дольше секунды после SIGTERM и добивает группу за полсекунды до срока. Задержка отпускается, как только хаб подтвердил итоги, и не позже чем за секунду до `InhibitDelayMaxSec`, даже если хаб недоступен. Сессию, остановленную так, продолжает следующее сообщение владельца или оркестратора.

- Разрешение polkit `org.freedesktop.login1.inhibit-delay-shutdown` по умолчанию дано всем, в том числе службе без сеанса входа (linger), но только если polkit установлен (пакет `polkitd`). На минимальной системе без него logind отказывает пользовательской службе (`AccessDenied`), и воркер пишет `shutdown_inhibit_unavailable`; проверка — `pkaction --action-id org.freedesktop.login1.inhibit-delay-shutdown --verbose`.
- Нужны хаб с возможностью `shutdown_stop_v1` и сопровождение того же выпуска. Со старым хабом задержка отпускается сразу, сессии ведут себя как раньше; сессии, начатые старым сопровождением, тоже.
- Без logind (контейнер, раннер) или без разрешения воркер пишет в журнал `shutdown_inhibit_unavailable` и работает как раньше. При `shutdown_inhibit = false` он к системной шине не подключается.
- Выключение в обход logind (`systemctl reboot --force`, `reboot -f`, потеря питания) сигнала не даёт: всё как без ключа.
- Обычный перезапуск службы (`systemctl --user restart canterlot-worker`) задержку не трогает: сопровождения живут дальше, как описано выше.
- Ключ старый воркер не знает (`deny_unknown_fields`): добавляйте его после выкатки нового бинарника.

Срок logind по умолчанию — 5 секунд; на машине с десятками сессий или медленным диском его можно поднять необязательным drop-in, воркер читает срок у logind сам:

```ini
# /etc/systemd/logind.conf.d/canterlot.conf
[Login]
InhibitDelayMaxSec=15s
```

Новый срок вступает в силу после перезагрузки машины; воркер читает его у logind при каждом взятии задержки, поэтому сам воркер перенастраивать не нужно.

### 6.5. Включение linger для пользователя

Чтобы пользовательская служба systemd не завершалась при выходе владельца из SSH-сессии, на машине воркера включается linger:
```bash
loginctl enable-linger $USER
```

Активация и запуск:
```bash
systemctl --user daemon-reload
systemctl --user enable --now canterlot-worker
```

---

## 7. Порядок обновлений

Обновление компонентов Canterlot выполняется без прерывания текущих агентских сессий с соблюдением строгого порядка.

### 7.1. Сборка артефактов

```bash
# 1. Сборка бинарников Rust
source ~/.cargo/env
cargo build --release -p canterlot-hub -p canterlot-worker

# 2. Сборка PWA
cd web && npm ci && npm run build && cd ..
```

### 7.2. Очерёдность перезапуска

1. **Хаб (LXC)**:
   ```bash
   install -m 0755 target/release/canterlot-hub /usr/local/bin/canterlot-hub.new
   mv -f /usr/local/bin/canterlot-hub.new /usr/local/bin/canterlot-hub
   systemctl restart canterlot-hub
   ```
   Бинарник кладётся рядом под новым именем и подменяется атомарным `rename` (`mv` в пределах одной файловой системы): работающий процесс держит старый inode, а путь сразу указывает на новый файл. `cp` поверх запущенного бинарника падает с `Text file busy`, а `install` прямо в целевой путь на мгновение оставляет его пустым. Раскладка по каталогам `releases/<sha>` со ссылкой `current` устроена так же: новый релиз кладётся рядом, ссылка меняется атомарным `rename`.
   *Хаб перезапускается первым*. На старте команда `serve` автоматически выполняет накат новых миграций базы данных PostgreSQL под advisory lock `sqlx`.
2. **Caddy (Web Server)**:
   При изменениях в PWA:
   - Обновите файлы сборки: `/var/www/canterlot/build/`.
   - Запустите скрипт генерации CSP: `export CANTERLOT_CSP="$(node web/scripts/print-csp.mjs https://chat.example.com)"`.
   - Перезагрузите сервис Caddy с обновлённой переменной окружения: `systemctl restart caddy` (или `caddy reload`).
3. **Воркер (Рабочая VM)**:
   ```bash
   install -m 0755 target/release/canterlot-worker /usr/local/bin/canterlot-worker.new
   mv -f /usr/local/bin/canterlot-worker.new /usr/local/bin/canterlot-worker
   systemctl --user restart canterlot-worker
   ```
   Воркер перезапускается последним. Процессы сопровождения запущены из того же файла (`supervisor_exe`) и переживают перезапуск, поэтому `cp` здесь падает при любой живой сессии. После подмены они дорабатывают на старом бинарнике, новые исполнения стартуют на новом.

### 7.3. Что выживает при обновлении

- **Процессы сопровождения и агентские CLI**: благодаря `KillMode=process`, вызову `setsid` и сохранению сессионных журналов `SJ` работа агентов продолжается без пауз.
- **Очереди сообщений и отложенные вводы**: хранятся в PostgreSQL хаба, планировщик подхватывает их сразу после старта хаба.
- **Вложения**: незавершённые загрузки файлов возобновляются с сохранённого байтового смещения (`Upload-Offset`).
- **Согласование протокола (`pilot_v1`)**: при реконнекте воркер и хаб заново согласуют возможности в handshake. Если хаб старше воркера, воркер придерживает новые факты; откат хаба на версию ниже уже задействованных возможностей не поддерживается ([docs/development.md](../development.md#обновление-контракта-пилота)).

---

## 8. Резервное копирование и восстановление

В соответствии с решением владельца ([pilot.md](../design/pilot.md#11-отступления-от-тз-решения-владельца) §1.1, §2) приложение самостоятельно не создаёт резервные копии:
- Бэкапы выполняются **исключительно средствами гипервизора Proxmox VE** (регулярные согласованные снапшоты и дампы LXC контейнера хаба и VM воркера).

### 8.1. Правило изоляции внешнего манифеста

> [!CAUTION]
> Файл внешнего манифеста инсталляции `manifest` (`/etc/canterlot/manifest/installation.toml`) **КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО** помещать внутрь набора снапшотов базы данных PostgreSQL!
> Он должен находиться на отдельной точке монтирования (bind-mount хоста или независимый storage volume), которая **НЕ** откатывается при восстановлении базы из снапшота.

Манифест хранит:
- `installation_id`: неизменный UUID инсталляции.
- `restore_generation`: текущий маркер поколения восстановления.
- Флаг незавершённой процедуры восстановления `restore_in_progress`.

### 8.2. Рассинхронизация состояния (State Divergence) в пилоте

При откате базы данных хаба из снапшота Proxmox без одновременного отката воркера возникает ситуация рассинхронизации: база данных хаба откатывается назад во времени, а локальные журналы воркера (`CJ` и `SJ`) содержат факты и события, которых хаб больше не помнит.

**Поведение пилота**:
1. При последующем подключении воркера к хабу расхождение курсоров фиксируется как неустранимая ошибка рассинхронизации: воркер возвращает ошибку `WorkerError::StateDivergence` ([crates/canterlot-worker/src/session.rs](../../crates/canterlot-worker/src/session.rs)).
2. Процесс воркера немедленно завершает работу с кодом выхода 1 ([crates/canterlot-worker/src/main.rs](../../crates/canterlot-worker/src/main.rs)). С `Restart=always` systemd перезапускает воркер каждые 3 секунды, и каждый запуск снова завершается той же ошибкой: в `journalctl --user -u canterlot-worker` это повторяющаяся строка `hub and worker journal cursors diverged`. До восстановления остановите службу (`systemctl --user stop canterlot-worker`).

**Штатные пути восстановления в пилоте**:
- **Синхронный откат**: одновременное восстановление LXC хаба и VM воркера из парных снапшотов Proxmox VE, снятых в один и тот же момент времени при остановленных сервисах.
- **Сброс локального состояния воркера**: администратор хаба выполняет ротацию токена со сбросом локального состояния через CLI ([crates/canterlot-hub/src/main.rs](../../crates/canterlot-hub/src/main.rs)):
  ```bash
  sudo -u canterlot canterlot-hub machine rotate-token \
      --config /etc/canterlot/hub.toml \
      --machine-id 019a1b10-0000-7000-8000-000000000001 \
      --reset-local-state
  ```
  После этого на машине воркера очищается каталог `~/.local/state/canterlot-worker`, записывается новый токен и служба запускается с чистого состояния.

### 8.3. Повреждённый локальный журнал воркера

Воркер ведёт четыре журнала в каталоге данных: `cj`, `inbox`, `receipts`, `ownership`. При старте он проверяет контрольные суммы каждого.

- **Оборванный хвост.** Процесс убит или питание пропало посреди записи: последняя запись обрезана концом файла. Воркер сохраняет точку обрезки (последнюю целую запись) и **не пишет новых номеров**, пока не сверит её с курсором хаба на первом рукопожатии. Курсор хаба не выше точки — нумерация продолжается как раньше, обрывок уходит в `<журнал>/quarantine/`, а ввод, чья передача могла начаться, остаётся неопределённым, а не возвращается в очередь. Курсор выше точки — журнал запечатывается.
- **Запечатанный журнал.** Файл `sealed` означает, что хранилище потеряло записи, которые хаб уже закоммитил. Воркер не выдаёт новые номера из запечатанного `CJ` и выходит с ошибкой `... is sealed; local recovery is required`, оставляя слово `journal_sealed` в `<data_dir>/fatal`. Запечатанный `SJ` воркер не роняет: исполнение проходит через потерянное владение и завершается, а `sealed` не даёт принять больший курсор хаба за расхождение. Машина показывает `cj_journal_sealed` или `sj_journal_sealed`.
- **Порча.** Испорчена запись, которая уже была записана целиком: журнал запечатывается сразу, как и потеря выше курсора хаба. Копии испорченного хвоста остаются в `quarantine/` до очистки каталога данных.

Владелец решает, что делать с локальным состоянием. Предупреждение `cj_journal_sealed` снимается ротацией токена со сбросом локального состояния (§8.2): хаб удаляет стопы и точки потерь машины и выпускает `machine_journal_stops_changed`. Предупреждение `sj_journal_sealed` снимается само, когда исполнение становится терминальным, и тоже сбрасывается вместе с локальным состоянием. До этого запечатанный журнал не переигрывается, чтобы не выдать потерянные номера заново.

Если воркер обновлён, а хаб ещё нет, сверка невозможна: воркер останавливается со словом `journal_seal_unsupported` в `<data_dir>/fatal`. Это не расхождение поколений и не повод стирать состояние: сначала обновляют хаб. Раннеру носитель выдаёт новый токен и чистое состояние сам, когда видит слово `journal_sealed`.

> [!NOTE]
> Автоматическая процедура управляемого восстановления с формированием нового `restore_generation`, передачей воркером отчёта о живых исполнениях и интерактивным подтверждением владельцем в UI (протокол R7, [docs/design/recovery.md](../../docs/design/recovery.md)) относится к **Этапу 4** и в пилотном контуре не поддерживается.

---

## 9. Чек-лист «перед первым запуском»

Перед открытием PWA в браузере выполните проверку каждого пункта:

- [ ] **1. Системный пользователь и PostgreSQL 18**: системный пользователь `canterlot` создан, служба `postgresql` активна, база `canterlot` создана, файл `/etc/canterlot/db.url` имеет права `0600` и доступен пользователю `canterlot`.
- [ ] **2. Манифест инсталляции**: каталог `/etc/canterlot/manifest` размещён на независимом томе вне снапшотов БД.
- [ ] **3. Первичная инициализация**: выполнена команда `canterlot-hub init --config /etc/canterlot/hub.toml`, создан файл `installation.toml`.
- [ ] **4. Межсетевой экран LXC**: `nftables` активен, порт 8080 доступен только с `10.0.0.2`, порт 7443 — только с `10.0.0.20`.
- [ ] **5. TLS-сертификаты**: сертификаты `ca.crt`, `hub.crt`, `hub.key` выпущены, SAN содержит имя `hub.example.internal` и IP `10.0.0.10`, файл `hub.key` защищён правами `0600`.
- [ ] **6. Секрет прокси**: файл `/etc/canterlot/proxy.secret` на хабе и `/etc/caddy/secrets/canterlot-proxy` на сервере Caddy содержат идентичный 32-байтный секрет и защищены правами `0600`.
- [ ] **7. Caddy**: блок `chat.example.com` зачищает семейства заголовков `Remote-*`, `X-Forwarded-*`, `X-Canterlot-Proxy` и `X-Canterlot-Client-Ip`, входа на прокси не спрашивает, выставляет `Content-Security-Policy` и проксирует `@api` (`/api/*` и `/healthz`) на `10.0.0.10:8080` с `header_up X-Canterlot-Proxy` и `header_up X-Canterlot-Client-Ip`.
- [ ] **8. Разрешение имени на воркере**: в `/etc/hosts` воркера прописана строка `10.0.0.10 hub.example.internal`, команда `getent hosts hub.example.internal` возвращает IP хаба.
- [ ] **9. Сопряжение машины**: выполнена команда `canterlot-hub machine add`, полученный токен сохранён в `~/.config/canterlot/token` с правами `0600`, UUID вписаны в `worker.toml`.
- [ ] **10. Права хранилища воркера**: каталог `~/.local/state/canterlot-worker` создан с правами `0700`.
- [ ] **11. Службы systemd**:
  - Хаб: `systemctl status canterlot-hub` активен (active/running).
  - Воркер: `systemctl --user status canterlot-worker` активен (active/running), директива `KillMode=process` установлена.
  - Linger: выполнен `loginctl enable-linger $USER`.
- [ ] **12. Первый вход**: `canterlot-hub auth recovery-link --push` (§4.4), владелец вошёл по ссылке и задал пароль или ключ доступа.
- [ ] **13. Тестирование прокси**: `bash scripts/check-proxy.sh https://chat.example.com` и затем с `--positive` (§4.3) завершаются с кодом 0.
- [ ] **14. Сквозная доступность и приёмка**:
  - Публичная проверка сертификата (`/healthz` сеанса не требует):
    ```bash
    curl -fsS https://chat.example.com/healthz
    # Ожидается: {"status":"ok"}
    ```
  - Локальная проверка готовности внутри LXC хаба:
    ```bash
    curl -fsS http://10.0.0.10:8080/readyz
    # Ожидается: {"status":"ok"}
    ```
  Для той же проверки внутри контейнера хаб вместо `curl` использует `canterlot-hub probe --config /etc/canterlot/hub.toml`: команда читает из конфига только `[http].listen` (при привязке к `0.0.0.0` или `::` обращается к loopback на том же порту), запрашивает `/readyz` с таймаутом 5 с и печатает в stdout одну строку JSON с полями `ready`, `version` и `status` (тело ответа или `null`). Код выхода `0` означает готовность, `1` — проверка не пройдена, `2` — хаб недоступен или конфиг не годится. Caddy не проксирует `/readyz`, поэтому проверять готовность через публичный адрес бессмысленно.
  - В браузере открывается `https://chat.example.com`, страница входа PWA принимает пароль или ключ доступа владельца.
  - В журнале хаба (`journalctl -u canterlot-hub`) фиксируется подключение воркера с сообщением: `session accepted` (атрибуты `kind = "session_accepted"`, `machine_id = ...`).

---

## 10. Ограничения и функциональность `TODO`

Следующие возможности зафиксированы в архитектуре, но не входят в текущую кодовую базу пилота:

1. **TODO: Пакетный установщик**: сборка deb/rpm пакетов отсутствует. Компоненты компилируются через Cargo и устанавливаются вручную.
2. **TODO: Автоматическая ротация TLS gRPC**: ротация сертификатов внутреннего центра сертификации и хаба выполняется вручную через OpenSSL.
3. **TODO: Автоматическое обновление CSP**: заголовок CSP генерируется утилитой `print-csp.mjs` и передаётся в переменную `CANTERLOT_CSP` при обновлении фронтенда.
4. **TODO: Автоматическое восстановление R7**: при рассинхронизации состояния воркер аварийно останавливается; автоматическая сверка фактов запланирована на этап 4.

---

## 11. Выкат скриптом `scripts/deploy`

Уже работающую ручную установку (юниты `canterlot-hub` и `postgresql`, конфигурация в `/etc/canterlot/`) в раскладку установщика переводит `canterlot adopt`; его фазы, окно и возврат описаны в [release-archives.md](release-archives.md#перенос-ручной-установки-canterlot-adopt). Перенос публикует gRPC и backend только на адресах, которые слушал нативный хаб, поднимает Caddy на шаге пробы (до неё в окне порт бэкенда никто не слушает) и выключает нативный `postgresql` только если в кластере нет чужих баз; после переноса юнит речи должен нести `RuntimeDirectoryPreserve=yes` (§12.4), иначе рестарт службы оставит контейнер со старым сокетом. Окно переноса запускайте внутри `tmux` (или `screen`): оборванный ssh-сеанс не должен убить команду. Если сеанс всё же оборвался или хост перезагрузился, `sudo canterlot adopt status` покажет фазу и следующие команды: `sudo canterlot adopt switch` продолжает окно, `sudo canterlot adopt abort` возвращает нативную установку, а после точки фиксации остаётся только `sudo canterlot adopt admit`. Раздел ниже остаётся ручным путём выката до одного успешного выпуска через `canterlot update` (27.11, этап 2, шаг 6).

Штатный выкат production — только этот набор (решение владельца после 1.19.0: до этого каждый выкат писал свой cutover-скрипт, и пять выкатов подряд, 1.16.0–1.18.1, падали на его пути записи). Сборку делает `scripts/build-release.sh` (контейнер Debian 13 на сборочной машине), а `scripts/deploy` проверяет готовый dist, раскладывает его, репетирует и выполняет один scripted cutover, проверяет результат и чистит старые релизы. Своего `build.sh` у набора нет.

Идентичность релиза — 12 hex-символов коммита; dist лежит в `.superpowers/deploy/dist/<sha12>`. Все хосты, пути и юниты — в `scripts/deploy/deploy.conf` (секретов там нет), а умолчания там и в `build-release.sh`/`gate-remote.sh` — нейтральный пример: значения своего стенда кладут в `.superpowers/site.env` (путь переопределяет `CANTERLOT_SITE_ENV`), образец — `docs/deploy/site.env.example`; явная переменная окружения главнее файла. Значения токенов, `credential`, манифеста, спек и `spec.toml` не читаются и не печатаются; `docker inspect` — только с `--format`, `printenv` — только для `CANTERLOT_CSP`/`GODEBUG`.

### 11.1. Порядок

Штатный порядок — **stage → репетиция → боевой прогон**. Боевой прогон — **только с токеном** от репетиции (или dry-run) того же плана, не старше 2 часов:

```bash
SHA=<12 hex релиза>; DIST=.superpowers/deploy/dist; SRC=<чекаут, из которого собран dist>
scripts/deploy/stage.sh "$SHA" --source "$SRC" --dist "$DIST"
scripts/deploy/cutover.sh "$SHA" --rehearse --source "$SRC" --dist "$DIST"   # общая предпроверка + весь путь записи, записи только печатаются
# печатает CONFIRM=<epoch>-<план>-<проверка>; боевой прогон — с ним, в течение 2 часов:
scripts/deploy/cutover.sh --execute "$SHA" --confirm <CONFIRM> --source "$SRC" --dist "$DIST"
# ручной инструмент, в штатный порядок не входит (только чтение):
scripts/deploy/cutover.sh "$SHA" --dry-run  --source "$SRC" --dist "$DIST"
```

Репетиция и боевой прогон начинают с одной и той же **общей предпроверки**: `preflight.sh` и `target-check.sh` цели (залитые каталоги на каждом хосте, dist, бинари, openapi, `EXPECT`, база не впереди; пропуск сравнения — провал). Поэтому репетиция — строгое надмножество dry-run, и отдельный dry-run перед ней не нужен. Каждый режим пишет **файл результата** (§11.4, «Файл результата»).

`verify.sh` и `retain.sh --apply` боевой прогон вызывает сам. Пошаговый ранбук для делегата — §11.7.

- **`--dry-run`** — ручной инструмент, только чтение: `preflight` и `target-check` против цели, ворота чтения, проверка обслуживания, превью слияния чанков, `verify.sh --dry-run` против развёрнутой базы, печать плана.
- **`--rehearse`** — репетиция (1.19.0 делал её руками): **весь** путь записи против живой системы, но каждая пишущая команда проходит через единственную точку `run_write` и только печатается строкой `WOULD-WRITE #N (метка): команда`. Все чтения, ожидания, разборы и циклы выполняются по-настоящему: ворота, снимок PID/тиков, скан управляющего воркера (обязан найти ровно живой процесс юнита), полное чтение самого свежего существующего дампа, цикл `readyz`, PID/exe/`NRestarts` хаба, разбор журнала хаба, чтение env и `version.json`, CSP, ожидание старта воркера против настоящего юнита — с подмешанными пустым `MainPID`, `MainPID=0` и ENOENT у `/proc/<pid>/exe` на переходе exec, плюс реальные переходы exec собственных коротких детей — разбор `state="live"` из журнала, счёт слияния чанков, обслуживание, `verify.sh` (loopback-проба только печатается), план `retain.sh` без `--apply`. Локально пишутся только state-файл снимка в `/tmp` и временные файлы счётчиков.
- **`--execute <id> --confirm <токен>`** — боевой прогон. Позиционный SHA в этом режиме не принимается, `--shadow` запрещён.
- **`--execute <id> --fast`** — боевой прогон **без токена и без vzdump**, для выпуска прикладного кода без миграций (см. «Быстрый путь» ниже). Флаг не доверяет вызывающему: `cutover.sh` сам, после предпроверки цели и до первой записи, проверяет условия (`skip_eligibility`) и при несогласии отказывает со статусом `refused`, `phase=eligibility`, кодом `fast_path_refused` — это сигнал `release.sh` идти полным путём. `--fast` несовместим с `--confirm`, `--rehearse` и `--dry-run`.
- **`--skip-ct-backup`** (с `--rehearse`, `--dry-run` или `--execute --confirm`) — прогон без vzdump; те же проверки, тот же код отказа, и токен dry-run или репетиции при отказе не выдаётся. Имя флага без слова vzdump нарочно: скан «идёт ли vzdump» ищет это слово в списке процессов. Флаг входит в хэш плана: токен репетиции без флага не открывает боевой прогон с ним, и наоборот; напечатанная команда боевого прогона флаг сохраняет.

**Быстрый путь.** vzdump и репетиция пропускаются по двум независимым признакам.

1. **Что меняется в коде** (`fastpath-classify.py`, вызывает `fastpath_eval`; `fastpath.sh SHA --source DIR --dist DIR` читает развёрнутые релизы, только чтение). Хэши только полные, 40 hex: развёрнутый — из `source=` в `RELEASE` его каталога, цель — из `source=` в `RELEASE` dist; оба разрешаются как есть (`git --no-replace-objects rev-parse --verify --end-of-options <полный>^{commit}`, ссылки `refs/replace` — отказ), ветка или тег с 12-значным именем ничего не подменяют. Diff — `git diff -z --name-only --no-renames` со статусом возврата: переименование — это удаление и добавление, имена не-ASCII не квотируются. Быстрым путь бывает, только если **каждый** изменённый файл входит в список прикладного кода: `crates/*/src/**` и `crates/*/tests/**`, `web/src`, `web/static`, `web/tests`, `web/e2e/**` (стенд Playwright, в сборку не входит), `docs/**`, `README.md`, `AGENTS.md` и `CLAUDE.md` в корне, `CHANGES.rst` и изменение одного номера версии в `Cargo.toml`, `Cargo.lock`, `web/package.json`, `web/package-lock.json`. Всё остальное — `scripts/**`, `docker/**`, `rust-toolchain*`, `.cargo/**`, `build.rs`, любая зависимость — требует репетиции. Каталог `crates/canterlot-hub/migrations/`, `db.rs`, `main.rs`, `installation*` и `presets*` хаба (загрузка миграций и то, что хаб исполняет при запуске вне манифеста: `installation::check`, `presets::seed_all_missing`) — полный путь; тест `serve_startup_calls_are_pinned` в `main.rs` ломается, если в ветке `Serve` до `serve()` появляется новый вызов. Классификатор запускается только как `fastpath-classify.py`: ни переменной окружения, ни иной подмены в рабочих скриптах нет (сбои вносит стенд своим `python3`).
2. **Что реально применит бинарь** (решает `cutover.sh`, git здесь не доверяется). `canterlot-hub migrations manifest --json` из залитого бинаря цели печатает каждую вшитую миграцию (версия, описание, контрольная сумма), `migration-compare.py` сверяет список с `_sqlx_migrations` живой базы: пропуск vzdump разрешён только при точном совпадении (те же версии, те же контрольные суммы, все строки успешны). Версия бинаря, которой нет в базе (включая пропуск ниже максимума), — `fast_path_refused` (полный путь). Версия базы, которой нет в бинаре, другая контрольная сумма или неуспешная строка — `migration_mismatch`, обычный жёсткий отказ, ручной разбор. Полный путь (без `--fast` и `--skip-ct-backup`) делает ту же сверку применённых миграций: версии, которых в базе ещё нет, для него норма (их накатит новый хаб), а расхождение применённых — тот же `migration_mismatch` до первой записи, в фазе `eligibility`, без токена; иначе хаб после flip вышел бы с `migration_error` при остановленном воркере. Не напечатанный бинарём манифест на полном пути — тоже отказ до записи (сверить нечем). Dry-run записывает оба случая как жёсткую ошибку и докладывает остальные проверки, а до заливки цели показывает сверку как `NOT RUN`. Манифест запускается от учётной записи службы (`HUB_SERVICE_USER`) под `timeout` (`MANIFEST_TIMEOUT`, 30 с), не от root, и на любом пути, в том числе полном, до выдачи токена его максимальная версия обязана совпасть с `migrations_last` из `RELEASE` цели: расхождение — негодный артефакт (`manifest_release_mismatch`), остановка до записи. Запрос идёт к базе, к которой подключён работающий хаб (в `pg_stat_activity` есть соединения пользователя хаба) и которая лежит в том же кластере: `system_identifier` (из `pg_control_system()`) сверяется с закреплённым `HUB_PG_SYSTEM_ID` или с записанным у последнего дампа (иначе `db_identity`). Нет ни закрепления, ни читаемой записи `.identity` — быстрому пути нечем доказать кластер (число соединений того же пользователя не доказательство): `fast_path_refused` и полный путь, который запишет идентичность для следующего выпуска. Полный путь делает ту же сверку до токена и до первой остановки (соединения хаба, `system_identifier` против закрепления или записи, иначе `db_identity`); без источника идентичности это первый выпуск на кластере: строка `first release on this cluster` в логе, и путь идёт дальше. Перед `pg_dump` идентификатор перечитывается: другой кластер, чем при сверке, — отказ до дампа, восстановление до flip поднимает хаб. `pg_dump` и восстановление называют тот же сокет (`-h`); рядом с дампом пишется `<дамп>.identity` (`system_identifier`, `database_oid`), а печатаемая команда отката несёт `--expect-system-id` и `--expect-db-oid`: `rollback-db.sh` сверяет их по тому же сокету до остановки хаба и любого `dropdb`, без них читает `.identity`, а без записи громко предупреждает. Сбой чтения `.identity` или файла фазы (ssh оборвался) — не «записи нет», а отказ до остановки хаба. Откат переживает частичное восстановление. Дамп заливается не в штатную базу, а в отдельную под уникальным именем восстановления (`<база>_rb_<8 hex>`); прежняя база снимается, только когда заливка прошла целиком, после чего база восстановления переименовывается в штатное имя (`ALTER DATABASE … RENAME`, oid не меняется). Сбой `createdb` или `pg_restore` оставляет прежнюю базу нетронутой. Рядом с дампом лежит `<дамп>.restore-phase`, одна строка `<фаза> <имя восстановления> <oid прежней базы> <oid базы восстановления или ->`: `verified` (прежняя база сверена, имя выбрано и записано до `createdb`), `created`, `loaded` (заливка прошла), `dropped` (прежняя база снесена), `restored`. Повтор той же напечатанной команды сверяет обе базы по ответу кластера через `postgres` до остановки хаба и продолжает с записанной фазы. Сносится только база, чей oid записан в фазе, и oid перечитывается ровно перед `dropdb`; база под именем восстановления в фазе `verified` (это наш `createdb`, чей oid не успели записать) принимается, а не сносится. Под штатным именем или под именем восстановления лежит база с другим oid (например, в фазе `dropped` оператор вернул под штатное имя исправную базу) — блок `STOP: rollback-db needs the owner` с причиной, фазой и фактической ссылкой хаба, до остановки хаба и без изменений. Без записи фазы отсутствующая база — отказ. `restored` — последняя фаза данных: хаб после неё уже мог принять записи владельца, поэтому повтор (например, потерялся ответ readyz) только поднимает хаб и проверяет его, без остановки, flip, `dropdb` и `pg_restore`; если ссылка хаба уже не на `--to`, повтор её не переключает, а печатает STOP. Упавший или неподтверждённый flip хаба (`--to`) поднимает хаб обратно, только если фазы ещё нет и ссылка прочитана и равна прежней; потерянный ответ после удавшегося `mv`, нечитаемая ссылка или повтор после частичного восстановления оставляют хаб остановленным с блоком STOP, где названы фаза и фактическая ссылка.

| путь | когда | что пропущено |
|---|---|---|
| `fast` | каждый файл в списке прикладного кода и манифест совпал с базой | репетиция (токена нет, боевой прогон `--fast`) и vzdump |
| `rehearsed` | миграций нет, но менялось что-то вне списка | vzdump (репетиция и боевой прогон с `--skip-ct-backup`) |
| `full` | миграции или их загрузка менялись, манифест не совпал, **или** что-то неясно | ничего |

Неясность — всегда `full`: hub, web и worker на разных релизах, ссылка ведёт в каталог без бинаря, работающие хаб и воркер запущены не из релиза по ссылке, раздаваемый PWA — не релиз веба, хэш не полный или не совпадает с именем релиза, нет `source=`, развёрнутый не предок цели, цель совпадает с развёрнутым, классификатор упал или ответил противоречиво, чтение ssh оборвалось после напечатанного ответа. Для обоих режимов пропуска: `HEAD` чекаута `--source` равен коммиту цели, отслеживаемые файлы чистые, исполняемая обвязка `scripts/deploy` побайтно равна обвязке коммита цели (`toolkit-bound.py`), а полный хэш `HEAD` входит в план токена (токен репетиции по одному коммиту не открывает прогон с другим `--source`). Одобренная база закреплена: ссылки перечитываются после предпроверки и перед стопом воркера (расхождение — `baseline_drift`), а flip хаба, воркера и PWA под lock выполняются только из ожидаемого прежнего релиза. Боевой прогон держит один замок (`DEPLOY_LOCK_FILE`, по умолчанию `<WORKER_BASE>/.cutover.lock`) от начала, до чтения базы и предпроверки, до конца восстановления; `rollback-db.sh` берёт тот же замок, второй запуск отказывает сразу с кодом `deploy_locked`. Шаг PWA проверяет ожидаемый прежний релиз веба до замены живого env; при чужом состоянии ничего не меняется и не откатывается (откатывается только то, что сделал этот прогон). Всё остальное в боевом прогоне — общая предпроверка, `spec_compat`, ворота, инвентарь сессий, стоп воркера, `pg_dump` с проверкой чтения до flip, flip, PWA, `verify.sh`, retention — идёт тем же кодом, что и по токену; без репетиции пропущен только её дубль полного прогона записи.

**Токен** (`<epoch>-<план>-<проверка>`) годен 2 часа (`CONFIRM_TTL=7200`) и привязан к id релиза и к хэшу точного плана (`plan_text` в `lib.sh`: цель, развёрнутые hub/web/worker, хэши `SHA256SUMS`/`RELEASE`/`EXPECT`/`csp.txt` из dist, хосты, пути, юниты, хэш текста самого toolkit и число хранимых релизов). Боевой прогон пересчитывает план до любого действия и отказывает с понятной причиной: просрочен (когда выдан и сколько минут назад), выдан для другого релиза или изменён, план изменился (оба хэша). Токен печатается только при PASS; провалившиеся dry-run и репетиция токена не дают. PASS решается по ошибкам всего прогона вместе с дочерними скриптами: `preflight.sh`, `target-check.sh`, `verify.sh` и `retain.sh` пишут свои `SOFT-FAIL` в общий файл прогона, и любой из них (кроме `SPEECH-SOFT`) — провал без токена, тот же счёт, что `soft_failures` в файле результата. Ручной запуск `cutover.sh` получает токен по тому же правилу.

`--shadow` (с `--dry-run` или `--rehearse`) разрешает проверять уже развёрнутый релиз — «выкатить то, что уже стоит»; равенство цели и развёрнутого релиза тогда не провал.

`source` любого скрипта набора ничего не исполняет: в начале стоит `[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0` (урок 1.16.1, когда `source` cutover-скрипта реально остановил воркер). Библиотеки (`lib.sh`, `tests/lib-harness.sh`, `tests/cutover-fixture.sh`) не исполняемые, и это проверяет линтер.

### 11.2. Проверка dist

`target-check.sh` проверяет цель только чтением:

- `SHA256SUMS` сходится, `RELEASE` содержит `sha=` и `source=` (полный 40-hex коммит, начинающийся с release id);
- `--version` хаба и воркера (и синтетического воркера) запускается и версии согласованы;
- `ldd` хаба/воркера/синтетического воркера не содержит `libssl`;
- максимальная версия символа GLIBC не выше `GLIBC_MAX` (по умолчанию 2.41, прод Debian 13);
- `canterlot-hub openapi` побайтно равен `docs/api/openapi.json` из чекаута `--source`;
- `EXPECT` (если есть) равен выводу `canterlot-worker capabilities` боевого воркера этого dist;
- `csp.txt` выведен из финального `web/200.html` того же dist, `_app/version.json` равен релизу, состав корня web взят из dist;
- залитые каталоги на хабе, веб-хосте и воркере совпадают с dist по каждому файлу; после слияния старых immutable-чанков допустимы только лишние файлы под `_app/immutable/`;
- миграции цели против базы: база не должна быть впереди, число ожидающих миграций печатается.

`stage.sh` кладёт на хаб весь `hub/bin` dist, вместе с `canterlot-speech` (сборка без CUDA). Есть ли он в релизе, печатается отдельной строкой: `bin/canterlot-speech staged (dictation)` или `WARNING: release … has no hub/bin/canterlot-speech: dictation will be unavailable on this release (not an error)`; релиз без службы законен. `preflight.sh` (ворота 3) сверяет `/etc/canterlot/speech.toml`, если он есть, со структурой `Config` нового `crates/canterlot-speech/src/config.rs` так же строго, как служба при запуске: неизвестные таблицы и ключи, обязательные ключи (`[asr]` с `model_dir` и `manifest_sha256`, `[vad]` с `path` и `sha256`), `sha256` ровно из 64 шестнадцатеричных символов. Нет файла — диктовка выключена, это не ошибка; несовпадение — строка `SPEECH-SOFT`, выкат идёт дальше. Таблицу `[dictation]` в `hub.toml` ворота 3 принимают сами, как только она появится в `HubConfig` выкатываемого исходника.

**Что релиз ждёт от воркера, объявляет сам релиз.** `scripts/release-build/in-container.sh` пишет в dist файл `EXPECT` (входит в `SHA256SUMS`) из вывода `canterlot-worker capabilities`: `format=1`, `capabilities=` (список `OPTIONAL_CAPABILITIES` из `crates/canterlot-worker/src/session.rs`) и `harnesses=` (харнессы этой сборки). `verify.sh` требует от машины в хабе все объявленные возможности и те объявленные харнессы, что включены в `worker.toml` (таблица есть и `enabled` не `false`; читаются только имена таблиц и ключ `enabled`). Релиз, который намеренно убирает харнесс или возможность, правки toolkit не требует. Dist без `EXPECT` (релизы до 1.20) — прежний список (`claude_histories_v1`, `path_probe_v1`; `claude_code`, `codex`, `opencode`) с предупреждением `WARNING: no …/EXPECT`. Условные возможности `runners_v1`, `claude_histories_v1` и `codex_multiple_choice_v1` `verify.sh` исключает из обязательных, когда в `worker.toml` соответственно нет непустого `[[runners.ssh]]`, таблицы `[claude_code]` или таблицы `[codex]` — то же правило, что в `advertised_capabilities` воркера; имя каждой исключённой возможности печатается с причиной, без значений конфигурации, а все прочие возможности из `EXPECT` остаются строго обязательными.

`stage.sh` копирует только tar-конвейерами, проверяет полный пофайловый состав и точный корень stagedir, публикует атомарным `mv -T` и не трогает `current`/`build`. Для openapi ему обязателен `--source` того чекаута, из которого собран dist. Stage-каталог хаба лежит рядом с релизами (`releases/.stage-<sha>`, каталог принадлежит root), а не в `/tmp` с предсказуемым именем. Он создаётся явно 0755 от root, tar распаковывает без владельцев сборочной машины, а дерево до сверки хэшей и запуска приводится к `root:root` без записи для группы и всех (каталоги и исполняемые 0755, остальное 0644): иначе бинарь получил бы UID сборочной машины, а umask 077 — непроходимый для службы каталог; залитый бинарь хаба печатает openapi от учётной записи службы (`HUB_SERVICE_USER`) под `timeout` (`MANIFEST_TIMEOUT`, 30 с), не от root: бинарь цели для заливки чужой код, как и для манифеста миграций в `cutover.sh`.

### 11.3. Инвариант живой сессии

`preflight.sh` снимает для каждого живого исполнения PID и стартовый тик супервизора, CLI и всех настоящих релеев (`mcp-relay` + exec id из `--socket .../executions/<id>/mcp.sock`), а PID воркера — отдельным множеством. Во время cutover проверяется инвариант, а не равенство множеств: **каждый записанный процесс обязан быть жив с тем же тиком**; новые транзиентные дети (вызовы инструментов, второй CLI на мгновение) допустимы и только печатаются (инцидент 1.17.0).

Ворота 3 `preflight.sh` сверяют боевые `worker.toml` и `hub.toml` со структурами конфига из исходников цели (`config-check.py --require`): неизвестная таблица или ключ — отказ (`deny_unknown_fields` уронил бы службу при старте), и отсутствующий обязательный ключ — тоже отказ, до любой записи, а не хаб или воркер, не стартовавшие после flip. Обязательным считается только то, что потребует serde: поле без `Option`, без `#[serde(default)]` у поля и у структуры (атрибут на несколько строк читается так же). Структуру со своим `impl Deserialize` (сейчас это `[runners]` хаба, которая сама разбирает `[runners.cloud]`) проверка не судит: ни её ключи, ни таблицы под ней обязательными не считаются. `speech.toml` проверяется так же, но мягко.

**Исключение: засыпание хаба.** Хаб версии 1.40 усыпляет сессию, простоявшую больше часа (`hibernate.rs`, миграция 0114): её CLI и `mcp-relay` уходят по замыслу, а строка исполнения получает `hibernate_requested = true`. Запись, пропавшая из-за этого, — ожидаемый уход, а не провал. Везде, где сверяется записанный инвентарь (после остановки воркера, после старта воркера, сверка после vzdump, чтения `verify.sh`), скрипт читает строку хаба только на чтение тем же `hub_psql`, и при `hibernate_requested = true` печатает `exec <id>: hibernated by the hub during the run (expected)` и пропускает остальные записи этого исполнения. Сам хаб после старта первые 10 минут ничего не усыпляет (`[hibernate].startup_grace`, [docs/configuration.md](../configuration.md)), так что на штатном cutover флаг обычно не встречается. Пропажа без флага (нет строки, флаг `false`, запрос не удался, хаб до 1.40 без колонки) остаётся `HARD-FAIL` как раньше; остальные инварианты (смена тика у живого процесса, записанный процесс без флага) не ослаблены.

Ворота 1 `preflight.sh` сверяют супервизоры из `/proc` со строками хаба. Живой строкой считается только `running`. Супервизор, чья строка находится в переходном состоянии (`created`, `starting`, `stopping`, `owner_lost`; см. `legal_transition` в `crates/canterlot-hub/src/executions.rs`), законен: делегат, запущенный за секунды до preflight, ещё в `starting` (dry-run 1.24.0 упал на этом ложно). Такие строки preflight ждёт до `SUPERVISOR_SETTLE_WAIT` секунд (по умолчанию 60, опрос каждые `SUPERVISOR_SETTLE_POLL`, по умолчанию 5), каждый раз перечитывая и хаб, и `/proc`. Если строка дошла до `running`, сессия проверяется как обычная и попадает в снимок тиков. Если строка всё ещё переходная, это SOFT-FAIL с названием состояния, и сессия в снимок не попадает. Супервизор без строки или с терминальной строкой (`stopped`, `failed`) — HARD-FAIL, без ожидания. Строка `running` без супервизора, как и раньше, HARD-FAIL. Неосвобождённая запись ownership такого супервизора отдельной ошибкой не считается. После `vzdump`, прямо перед стопом воркера, cutover сверяет сессии заново в обе стороны (`preflight.sh --inventory`, шаг 3 в §11.4): сессия, начатая после снимка, либо проходит ту же сверку и входит в снимок тиков, либо прогон отказывает до стопа. После стопа `snapshot_drift` по-прежнему сверяет только записанные процессы. `verify.sh` и проверка обслуживания сверяют только направление «строка `running` → процесс», лишние каталоги исполнений лишь печатают, поэтому переходные строки их не задевают.

Остановка юнита не доказывает отсутствие воркера: `find_control_worker` берёт кандидатов с basename `canterlot-worker` у exe или argv[0], пропускает только точные подкоманды `supervise`/`mcp-relay`/`lease`/`job-shim` (оболочка задачи на месте и её хранитель живут своей сессией и переживают перезапуск воркера, поэтому выкат можно запускать через `job_run`), не матчит подстроку в пути (инцидент 1.16.0). Из кандидатов прод-воркером считается процесс, у которого exe (с отрезанным ` (deleted)`: бинарь релиза удалён после старта) или абсолютный argv[0] лежит под корнем установки `WORKER_BASE` (`~/.local/opt/canterlot`, то есть `current` и `releases/<sha12>`), либо `run` с `--config`, указывающим на прод-конфиг `WORKER_CONFIG`, откуда бы ни был запущен бинарь; процесс с нечитаемым exe и относительным argv[0] тоже считается (классифицировать нельзя). Тестовые воркеры стек-тестов делегатов (`<worktree>/target/debug/canterlot-worker run --config <стек>/worker.toml` против одноразового хаба) выкат не блокируют (репетиция 1.23.2): скан пишет одну строку `control-worker scan: ignoring non-production canterlot-worker processes …` с pid и путём бинаря, без прочих аргументов. В отчёте перечисляются все найденные прод-воркеры через `; `, и репетиция требует ровно один — `MainPID` юнита. `preflight.sh` считает прод-сессиями только сопровождения с `--exec-dir`, равным прямому каталогу `WORKER_DATA/executions/<id>`: сопровождения тестовых воркеров из worktree под `WORKER_DATA` в сверку с хабом не попадают. Сканы `/proc` сопоставляют argv точно, без `pgrep -f` и без подстроки по склеенной командной строке.

### 11.4. Один scripted cutover

Порядок один и тот же, окно остановки не ждёт человека. Каждая запись идёт через `run_write` (в репетиции — печать), каждое чтение после записи сверяется с ожидаемым состоянием:

1. проверка токена; **общая предпроверка** репетиции и боевого прогона: `preflight.sh` и `target-check.sh` (§11.2) против цели — dist, бинари, openapi, `EXPECT`, залитые каталоги на каждом хосте, база не впереди цели; провал или пропуск сравнения — отказ до любой записи; ворота чтения (KillMode=`process`, живые исполнения, нет открытых stop/interrupt и компактификаций, миграции, нет `vzdump` и блокировки CT, `readyz`, вне окна 03:30); инвариант сессий; резерв цели и предыдущих релизов на всех хостах; скан управляющего воркера: ровно процесс `MainPID` юнита и ничего больше;
2. свежий `vzdump` **пока хаб и воркер работают**: `--mode snapshot` атомарен на уровне CT и тишины писателей не требует, а длится он 20–70 с, которые больше не входят в простой. Вывод обязан содержать `Backup job finished successfully`, id архива разбирается и по форме `ct/<ctid>/<время>Z`, notes `pre-<sha>-<ts>`. Без новых миграций (`--fast`, `--skip-ct-backup`) шаг пропускается: `vzdump_done=no`, `vzdump_skipped=yes` и причина в файле результата, а точка отката — только проверенный `pg_dump` (шаг 5);
3. **ворота чтения и инвентарь сессий заново** (за время vzdump сессии могли измениться; без vzdump они всё равно идут, прямо перед стопом): каждый записанный процесс жив с тем же тиком; затем `preflight.sh --inventory` сверяет в обе стороны, как ворота 1: строки `running` ↔ супервизоры `/proc` ↔ неосвобождённые записи ownership. Строка без супервизора, супервизор без строки, сиротская запись — отказ с кодом `session_inventory`; сессия в `created`/`starting`/`stopping`/`owner_lost` после ожидания `SUPERVISOR_SETTLE_WAIT` — отказ с её кодом. Сессия, начатая после preflight и прошедшая сверку, входит в снимок тиков (дальше её сторожит `snapshot_drift`), её `spec.toml` проверяется, а `spec_compat` запускается против каждого нового бинаря супервизора (бинари первого снимка не повторяются); снимок до сверки остаётся рядом, `<state>.before-regate`. Ссылка хаба не сдвинулась, скан управляющего воркера снова находит ровно процесс `MainPID` юнита. Любое расхождение — отказ до стопа воркера; восстанавливать нечего, воркер не останавливался;
4. стоп воркера; остановка подтверждается чтением (`ActiveState`), не паузой; управляющих воркеров не осталось; инвариант сессий без воркера;
5. **стоп хаба и дамп.** Единственный клиент базы — хаб: пока он работает, он принимает ввод владельца из PWA, ответы на разрешения и срабатывания планировщика, а `pg_dump` фиксирует снимок на своём старте. Всё, что хаб записал бы между снимком и своим рестартом, при откате базы на этот дамп пропало бы без следа, поэтому перед дампом хаб останавливается (`systemctl stop` под host lock, остановка подтверждается чтением `ActiveState`) и стоит до старта на новом релизе (шаг 6): перерыв хаба включает дамп и его проверку. Затем `pg_dump -Fc -Z zstd:3` при остановленных воркере и хабе (писателей у базы нет) под именем с меткой прогона; дамп проверяется **до** flip хаба: `pg_restore --list` (TOC содержит `_sqlx_migrations`), полное чтение `pg_restore -f /dev/null` и размер не меньше `DUMP_MIN_BYTES` (64 МБ: zstd-дамп примерно на 13% меньше gzip);
6. flip хаба под host lock, отдельное чтение ссылки, один старт остановленного хаба (`systemctl restart`: если юнит кто-то успел поднять, он всё равно выйдет на новый бинарь), `readyz`, миграции, `migrations_applied` в журнале с момента старта, PID/exe хаба только непустые и ненулевые (урок 1.19.0), `NRestarts=0`; печатается перерыв хаба `hub interruption: N s (stop before the dump -> readyz ok)`;
7. flip воркера и один старт; защищённое ожидание `MainPID` с читаемым exe (`wait_worker_exe`: пустой `MainPID`, `MainPID=0` и ENOENT на переходе exec — не обрыв `set -e`, а следующий опрос; инцидент 1.18.1); exe из нового релиза; ожидание **голого** `state="live"` в журнале юнита (инциденты 1.16.0 и 1.19.0: разбор без конвейера с ранним выходом); `NRestarts=0`; инвариант сессий; печатается строка `downtime: worker N s (stop -> state=live), hub N s (stop before the dump -> readyz ok)`; на 1.32–1.34 простой воркера по этому порядку — около 25 с. Перерыв хаба лежит внутри простоя воркера: это дамп, его полная проверка, flip и старт хаба с миграциями, то есть простой воркера без ожидания его остановки в начале и его старта в конце. Раньше хаб не отвечал только на время своего рестарта (секунды), теперь к ним добавились дамп и проверка; PWA на это время теряет соединение, а воркеры раннеров на других машинах копят журналы и переподключаются сами;
8. PWA **после доказанно живого воркера**: `canterlot.env.<sha>` из `csp.txt` (0600, чтение назад), flip `build`, один `docker compose up -d caddy` (id контейнера до/после печатается), `version.json` и CSP в контейнере. Успех flip решает отдельное чтение ссылки; если оно оборвалось, ссылка перечитывается под host lock, а не читается как «flip не было». Не прочиталась и так — состояние неизвестно: откат под тем же замком возвращает прежний build, если ссылка указывает на новый релиз, вместе с прежним env (иначе новый билд отдавался бы со старым CSP). Все ошибки мягкие: предыдущий build и env возвращаются, а воркер ради PWA не гасится и не перезапускается никогда;
9. **служба диктовки** `canterlot-speech` (§12) после доказанного старта воркера, чтобы ожидание не удлиняло простой: юнит установлен, включён, есть `/etc/canterlot/speech.toml` и `bin/canterlot-speech` в релизе — один `systemctl restart` под `timeout` (`SPEECH_RESTART_TIMEOUT`, 30 с) и ожидание ответа `canterlot-speech health` от имени `canterlot` (`SPEECH_HEALTH_WAIT`, 20 с); в релизе нет бинаря — юнит останавливается и выключается, чтобы не остался в `failed`; юнита нет, нет `speech.toml` или юнит выключен руками — строка «dictation unavailable» или «switched off by hand», юнит не трогается. Сбой любого из этих шагов печатается строкой `SPEECH-SOFT` и попадает в итог (`speech: …` в строке `cutover done`), но не идёт в счёт мягких ошибок: токен dry-run и репетиции, проверка и откат от диктовки не зависят;
10. **слияние старых чанков PWA** после старта воркера и до любой чистки: `_app/immutable` до трёх предыдущих релизов веба копируется в новый релиз `cp -rn` под web lock (открытые вкладки догружают свои чанки); затем чтение: ни одного пропущенного относительного пути из каждого источника и каждый файл dist нового релиза байт в байт на месте (`sha256sum -c`);
11. **обслуживание**: у каждой живой сессии есть каталог исполнения и сокет `/run/user/<uid>/canterlot/<id>.sock`; на хостах нет `current.new`, `build.new` и `releases/.stage-*`; `canterlot.env.<web>` — 0600 и равен живому env. Нарушения — мягкие ошибки (в dry-run и репетиции — провал);
12. `verify.sh`: два чтения (пауза `VERIFY_READ_GAP`, 60 с), версии, миграции, соединение воркера в текущем запуске, **каталог машины после старта** — возможности и харнессы из `EXPECT` релиза (с ожиданием до `CATALOG_WAIT` секунд), CSP, precompressed `Content-Encoding` (`br`/`zstd`/`gzip`, мягкая ошибка) на первом по `LC_ALL=C` полностью предсжатом JS-ассете релиза, счётчики ошибок журналов (в «новое» окно хаба и воркера входят только строки текущего запуска юнита за последние 30 минут: `_SYSTEMD_INVOCATION_ID`, а без него — с `ActiveEnterTimestamp`, о чём пишет строка журнала; WARN прежнего процесса до переключения не считаются, суточная база читается по юниту целиком; упавший после выката и перезапущенный systemd процесс хаба или воркера — жёсткая ошибка по `NRestarts` больше 0 (`verify_hub`, `verify_worker`; в dry-run и репетиции счётчик только печатается, без свойства строка журнала сообщает, что перезапуски не проверялись); новый вид WARN/ERROR хаба против суточной базы — жёсткая ошибка, кроме видов WARN из `VERIFY_WARN_KINDS_OK`, по умолчанию `config_key_deprecated sign_in_global_lock client_ip_missing`, и видов сбоев движка диктовки из `SPEECH_WARN_KINDS_SOFT` (`engine_load_failed engine_failed engine_exited speech_engine_failed speech_protocol_error`: сбои службы и WARN хаба о диктовке), которые идут строкой `SPEECH-SOFT`; неудачные входы, отказы CSRF на публичных путях входа и пределы запусков QR и ключа доступа хаб пишет INFO и в счёт не идут), курсоры SJ/CJ, коды сайтов (`SITE_CODES`: `hub.example.com` отдаёт оболочку PWA с кодом 200, `auth.example.com` не проверяется — узел выключен); в конце — диктовка, только мягко: состояние юнита, `canterlot-speech health --socket /run/canterlot-speech/speech.sock` локальным CLI на хабе от имени `canterlot` (без входа владельца и без HTTP), виды WARN/ERROR журнала `canterlot-speech` за 30 минут (сбои движка — ожидаемые, прочие — новые, все `SPEECH-SOFT`) и число строк `speech_unavailable` уровня INFO;
13. **база GeoIP**: путь выкат спрашивает у выкатываемого хаба (`canterlot-hub geoip path --config /etc/canterlot/hub.toml` печатает действующий `[auth.geoip].path`, так что выкат и хаб смотрят в один файл); если файла на хабе нет или он старше `GEOIP_MAX_AGE_DAYS` (35) дней, `canterlot-hub geoip update` от имени `canterlot` через `run_write` (в репетиции печатается, dry-run только сообщает возраст); неудача — мягкая ошибка, места входа остаются пустыми;
14. retention (`retain.sh --apply`) под своими `/proc`-guard'ами; цель и предыдущие релизы передаются `--keep`;
15. чек-лист проверок со входом для владельца и шаблон раздела журнала выката.

**Loopback-Caddy** для precompressed (решение владельца: допустим в боевом прогоне): один одноразовый процесс `caddy run` внутри контейнера на `127.0.0.1:18080` для всех трёх кодировок, под `timeout` (`PROBE_LIFETIME`, 60 с), с ловушкой на `EXIT`/`INT`/`TERM`/`HUP`; занятый порт — отказ до старта; старт и останов (`probe: loopback caddy pid N started/stopped`) попадают в журнал, а отдельное чтение после пробы доказывает, что порт снова закрыт. Проверяется первый по `LC_ALL=C` `.js`-файл под `_app/immutable`, у которого в релизе есть все три соседа (`<файл>.br`, `<файл>.zst`, `<файл>.gz`); если такого файла нет, это `SOFT-FAIL`, как и любая другая неудача пробы. В репетиции проба только печатается, в dry-run — `SKIPPED`.

Политика отката — по записанным фактам, а не по имени фазы: `vzdump` снят, воркер остановлен (проверено), дамп проверен, ссылка хаба прочитана назад под host lock, новый воркер доказан живым; в `STOP-AND-REPORT` они печатаются строкой `facts:`. **До** flip хаба любая неудача или сигнал — восстановление до flip: если воркер уже останавливали, он поднимается на прежнем релизе; если под дамп уже останавливали и хаб, сначала поднимается он — на том же прежнем релизе, на который по-прежнему указывает `current`, с ожиданием `readyz` (ссылка и база нетронуты, миграции не накатываются); если ничего не останавливали (vzdump, повторные ворота) — восстанавливать нечего, ничего не трогается. Хаб не ответил `readyz` — воркер всё равно возвращается на прежний релиз, `recovery=needs_owner`, а блок печатает команду старта хаба. Неудача внутри flip хаба решается чтением ссылки под тем же host lock: точно прежняя — восстановление до flip, иная или нечитаемая — как после flip. **С** flip хаба воркер гасится только пока он не доказанно жив на новом релизе (не дошёл до `state="live"`, exe не из нового релиза, `NRestarts` != 0, инвариант сессий нарушен); после этого (PWA, диктовка, слияние чанков, обслуживание, проверка, retention) неудача или сигнал — СТОП-и-доклад с точным состоянием, а хаб, PWA и воркер остаются работать, резервы не снимаются, retention пропускается. Причина: оркестратор и доклады живут на той же машине воркера, и его остановка глушит все отчёты (после 1.19.1 владелец поднимал воркер руками 25 минут, хотя релиз уже был проверен живым). Точек восстановления две, и они разные: `vzdump` прогона снят раньше, пока воркер работал (весь CT); проверенный `pg_dump` снят после стопа воркера и хаба и несущий для отката базы — `rollback-db.sh` берёт его. Восстановление `vzdump` теряет записи между ним и стопом воркера, поэтому это запасной путь на случай непригодного дампа. **У выпуска без новых миграций (`vzdump_skipped=yes`) точка одна — проверенный `pg_dump`**: vzdump не снимался, строка `facts:` печатает `vzdump done=no (skipped: …)`, а в блоке STOP строка `this run's vzdump` говорит «none (skipped …)», и запасного пути через vzdump нет: если дамп непригоден, решает владелец (последний плановый vzdump PBS по расписанию — вне прогона). Precompressed `Content-Encoding` — мягкая ошибка, как и остальные PWA-проверки. Автоматического отката базы нет никогда; ручной откат — только `rollback-db.sh` с проверенным дампом. PWA-ошибки мягкие: записать, вернуть предыдущий build, продолжить. Неудача репетиции ничего не восстанавливает (восстанавливать нечего) и пишет `REHEARSAL FAIL at phase …`.

**Блок STOP строится по фактам**, тем же трём состояниям:

- **до flip хаба** — блок `STOP BEFORE THE HUB FLIP` (без `STOP-AND-REPORT`): что сделал скрипт (`recovery`), шаг для `needs_owner` (воркер на прежний релиз и старт) и снятие резервов; flip хаба и базы в нём нет. Если хаб уже останавливали под дамп, заголовок говорит об этом, а первым шагом (только когда `hub readyz` в блоке не `ok`) печатается старт хаба на прежнем релизе под host lock. Отказ до `vzdump` (`refused`) блока не пишет;
- **хаб переключён, новый воркер не доказан** — прежняя таблица отката (строки 0–5: блок входа в Caddy, flip хаба назад, восстановление базы `rollback-db.sh`, PWA, воркер, резервы);
- **новый воркер доказанно жив** (подключился к новому хабу, в том числе сигнал во время PWA) — только вперёд: обычный шаг — лишь возврат прежнего билда PWA (команда печатается) и снятие резервов; откат хаба, восстановление базы из дампа прогона и откат воркера названы только как «reviewed recovery, causes state_divergence» без готовых команд: журналы воркера могли уйти дальше дампа, а старый хаб останавливается на `VersionMissing`. Решение — с владельцем, условия старого хаба описаны ниже. Та же формулировка стоит в заметке после `cutover done`.

**Сигналы до конца.** Ловушка прогона взведена и во время итогового отчёта (план, чек-лист, шаблон журнала): сигнал там у боевого прогона — `stop_and_report` с блоком «только вперёд» (`signal=` записан, код выхода 1), у репетиции — `fail` без токена. Сигналы глушатся только на последнем шаге — печать токена, запись файла результата и выход идут одним целым, поэтому `status=done`/`pass` всегда означает код выхода 0 и пустой `signal`.

**Файл результата.** Каждый режим `cutover.sh` (dry-run, репетиция, боевой прогон) на любом выходе — успех, отказ, восстановление до flip, `STOP-AND-REPORT`, сигнал — пишет машиночитаемый файл, по нему `release.sh` решает, публиковать ли релиз. Путь: `--result FILE`; без него — рядом с логом, если stdout перенаправлен в файл (`cutover-1.35.0.log` → `cutover-1.35.0.result`); иначе `$TMPDIR/canterlot-cutover-<sha>-<режим>-<время>.result`. Путь печатается последней строкой `result file: …`. Формат — строки `ключ=значение` в фиксированном порядке, значение до конца строки (без кавычек, без переводов строк), пустое значение — «нет данных»:

| ключ | значение |
|---|---|
| `format` | `1` (меняется только при несовместимом изменении) |
| `mode` | `dry-run`, `rehearse`, `execute` |
| `status` | `pass` (dry-run/репетиция прошли, токен выдан); `fail` (dry-run/репетиция не прошли, токена нет); `done` (боевой прогон завершён); `stop_and_report` (неудача или сигнал после flip хаба, блок отчёта напечатан); `failed_before_flip` (неудача или сигнал после первой записи в прод — vzdump или стоп воркера — до flip хаба, выполнено восстановление до flip); `refused` (боевой прогон отказал до vzdump и стопа: аргументы, токен, предпроверка, ворота) |
| `exit_code`, `signal` | код выхода; `INT`/`TERM`/`HUP`, если прогон прервал сигнал |
| `release`, `plan` | release id и хэш плана |
| `token`, `token_valid_until` | токен и срок (только `pass`) |
| `started_at`, `finished_at` | UTC, ISO 8601 |
| `phase` | последняя фаза (`token` — боевой прогон отказал на проверке токена, до любой записи) |
| `vzdump_done`, `worker_stopped`, `dump_verified`, `hub_flipped`, `worker_live` | записанные факты, `yes`/`no` |
| `pg_system_identifier`, `pg_database_oid` | идентичность кластера и базы, записанная с дампом (боевой прогон) |
| `vzdump_skipped`, `vzdump_skip_reason`, `confirm` | vzdump пропущен (`--fast`, `--skip-ct-backup`) и почему; чем подтверждён боевой прогон: `token` или `fast` (пусто — не боевой) |
| `recovery` | для `failed_before_flip`: `nothing_to_recover`, `worker_restarted` (воркер снова на прежнем релизе; если под дамп останавливали хаб, он тоже снова отвечает `readyz`), `needs_owner` (воркер не поднялся на прежнем релизе, остановленный хаб не ответил или его ссылка после стопа ведёт не на прежний релиз: сверка ссылки и старт идут одним действием под замком хоста, и на чужой ссылке хаб не стартует) |
| `hard_failures` | число событий HARD-FAIL прогона, включая отказы дочерних `preflight.sh`, `target-check.sh` и `verify.sh`, а также проверок `cutover_hard`/`cutover_hard_after` |
| `soft_failures`, `soft_by_kind` | мягкие ошибки без диктовки, всего и по видам (`pwa:1,verify:2`; вид — шаг: `pwa`, `chunk_merge`, `maintenance`, `verify`, `geoip`, `retention`, `worker`, …), включая ошибки дочерних `verify.sh`/`retain.sh` |
| `fail_codes` | коды отказов через запятую, по алфавиту, без повторов (пусто — отказов нет); пишут и дочерние `preflight.sh`, `target-check.sh`, `verify.sh`. **Переходные** (проходят сами, по ним `release.sh` повторяет репетицию): `session_starting` (живой супервизор, строка исполнения в `created`/`starting`), `vzdump_busy` (идёт `vzdump` или CT под блокировкой `backup`). Непереходные: `session_stopping` (строка в `stopping`/`owner_lost`), `ct_locked` (иная блокировка CT), `hub_readyz`, `backup_window` (окно 03:30: ждать окна, а не повторять), `token_expired`, `token_plan_changed`, `token_invalid` (отказ токена, всегда при `phase=token`, то есть до любой записи), `session_inventory` (строки, супервизоры и ownership не сходятся: в preflight или при сверке после vzdump), `verify_versions`, `verify_migrations`, `verify_worker`, `verify_hub`, `verify_ticks`, `verify_acks`, `verify_pwa`, `verify_csp`, `verify_site`, `verify_not_run` (отказ `verify.sh` по области: версии и RELEASE, миграции, воркер, хаб, тики, курсоры SJ/CJ, PWA, CSP, коды соседних сайтов, невыполненное сравнение; все непереходные), `unknown` (любой отказ без своего кода, в том числе чужой управляющий воркер). Отказ дочернего скрипта объясняется его кодами, только если он вышел своим обработанным путём: перед таким выходом скрипт пишет отметку с кодом выхода в файл, который ему дал `cutover.sh` (`run_child`). Смерть по `set -e`, необработанный сбой или сигнал ребёнка добавляют `unknown`, даже если до этого он записал переходный код, — такой отказ `release.sh` не повторяет |
| `speech_soft_failures`, `speech_summary` | диктовка отдельно (никогда не блокирует) |
| `web_release` | релиз, на котором осталась PWA |
| `worker_downtime_s`, `hub_interruption_s` | простой воркера (стоп → `state="live"`) и перерыв хаба (стоп перед дампом → `readyz` на новом релизе: дамп, его проверка, flip и старт), секунды |
| `worker_stop_at` | UTC стопа воркера |
| `vzdump_notes`, `vzdump_archive`, `dump` | точки восстановления боевого прогона (`dump` — полный путь проверенного дампа на хабе) |
| `stop_block` | путь файла с блоком (`<результат без .result>.stop.txt`): `STOP-AND-REPORT` после flip хаба или `STOP BEFORE THE HUB FLIP` у `failed_before_flip` |
| `log` | путь лога, если stdout — файл |

Публиковать можно только при `status=done`, `exit_code=0`, пустом `signal`, коде выхода самого процесса 0 и `soft_failures=0`; `speech_soft_failures` не мешает.

**Откат хаба на релиз без собственного входа (1.29 и раньше): сначала блок входа в Caddy.** Такой хаб берёт владельца из `Remote-User` прокси с секретом, а Caddy после перехода на собственный вход ни логина, ни пароля не спрашивает. Поэтому до flip хаба назад (строка 1 таблицы отката в `STOP-AND-REPORT`) и до `rollback-db.sh --to <старый релиз>` в Caddy возвращается `basic_auth` или `forward_auth` (копия Caddyfile, `caddy validate`, reload), чистка `Remote-*` остаётся, затем `check-proxy.sh`. Это правило стоит строкой 0 в таблице отката `cutover.sh` и напоминанием в `rollback-db.sh`. Там же, до старта старого хаба:

- из `/etc/canterlot/hub.toml` убрать таблицу `[auth]` (вместе с `[auth.geoip]`) и ключ `session_check_interval` в `[http.ws]`: конфиг старого хаба `deny_unknown_fields`, с ними он не стартует;
- если старый хаб пойдёт на этой же базе (без `rollback-db.sh`), отменить ждущие пуши входа: старый хаб не читает строку пуша без разговора, и весь его проход доставки падает, пока они не устареют.
  ```bash
  ssh hub "runuser -u canterlot -- psql -h /var/run/postgresql -d canterlot -c \"update owner_pushes set state='cancelled',updated_at=clock_timestamp() where state='pending' and kind in ('sign_in','sign_in_failures','sign_in_lock','session_country')\""
  ```
  После `rollback-db.sh` с дампом до релиза этого не нужно: таких строк там нет.
- откат воркера ниже этого релиза: сначала убрать `[execution].delegate_mcp_servers` из `worker.toml` (тот же `deny_unknown_fields`).
- подсказки следующего сообщения (миграция `0089_prompt_suggestions`, возможность `prompt_suggestions_v1`) откатываются в любом порядке и без ручных шагов. Новый хаб не ставит флаг запуска старому воркеру; таблицы `prompt_suggestion_settings` и `prompt_suggestions` старый хаб не читает. Исполнение, запущенное при новом хабе, переживает откат хаба вместе с CLI и флагом `--prompt-suggestions` и продолжает писать в журнал записи `PromptSuggested`. Воркер заново читает возможности хаба при каждом подключении потока данных и хабу без `prompt_suggestions_v1` отправляет вместо каждой такой записи, в том числе записанной до отката и ещё не подтверждённой, безвредную диагностику `prompt_suggestion_unsupported` с тем же номером: журнал подтверждается подряд, сессия не останавливается, текст подсказки на старый хаб не уходит. Подсказки такого исполнения при старом хабе теряются; новые исполнения старый хаб запускает без флага.
- подсказка в основном ответе Pi, Codex и OpenCode (миграция `0188`, возможность `inline_next_v1`) откатывается без ручных шагов: старый хаб не присылает ревизию согласия, старый воркер не понимает поле и запускается как раньше. Согласие версии 1 снимается миграцией и требует явного повторения; новая инструкция и подтверждение ревизии в блоке старому хабу не уходят. Выключение сразу перестаёт показывать и подставлять подсказку, а инструкция уже начатого процесса может влиять на ответы до его перезапуска.

**Откат хаба ниже релиза со статусом провайдеров.** Если в `/etc/canterlot/hub.toml` добавлена таблица `[provider_status]` (вместе с `[provider_status.claude]` и `[provider_status.codex]`), её убирают до старта старого хаба: тот же `deny_unknown_fields`. Без таблицы новый хаб опрашивает страницы с умолчаниями, и править конфиг не нужно. Релиз добавляет миграцию `0088_provider_status` (таблица `provider_status`), поэтому откат хаба после неё — строка 2 таблицы отката: полное восстановление базы из дампа прогона, а не flip назад на той же базе.

**Откат хаба ниже релиза с диктовкой.** Таблица `[dictation]` в `/etc/canterlot/hub.toml` (ключи `enabled`, `socket`) убирается до старта старого хаба: тот же `deny_unknown_fields`, что у `[provider_status]`. Миграция `0091_dictation_terms` (словарь замен) подчиняется тому же правилу, что `0088_provider_status`: откат хаба после неё — строка 2, полное восстановление базы из дампа прогона. Служба `canterlot-speech` идёт за релизом хаба: после любого flip хаба назад её перезапускают, а если в том релизе нет `bin/canterlot-speech`, останавливают и выключают (`systemctl stop canterlot-speech && systemctl disable canterlot-speech`), чтобы юнит не остался в `failed`. `rollback-db.sh` делает это сам после старта старого хаба и пишет итог строкой `speech: …`; ручная команда для строки 1 напечатана в отчёте `STOP-AND-REPORT` вместе с состоянием юнита. Выключенный так юнит следующий выкат не включает обратно (он уважает выключение руками): после возврата на релиз с диктовкой — `systemctl enable --now canterlot-speech`.

### 11.5. Retention

Автоматически после проверенного cutover (решение владельца). `retain.sh` держит 3 свежих релиза на компонент плюс каждый релиз, из которого живёт процесс (`/proc/<pid>/exe`), плюс всё, что передано `--keep` (цель и предыдущие релизы каждого компонента); локальный dist — так же (3 свежих + `--keep`). Никогда не удаляются цель, цели `current`/`build`, релиз, который реально раздаёт Caddy, и зарезервированные живой операцией. Без `--apply` только печатает план. Удаление — только буквальными абсолютными путями: каждый путь печатается (`REMOVE <путь>`) и проверяется заново непосредственно перед удалением (форма пути, имя релиза, не `current`/`build`, ни один процесс не исполняет файл из каталога, нет резерва); финальная сверка и удаление — одной удалённой командой под тем же `.deploy.lock`, что у flip и recreate; каждое удаление идёт через `run_write`, а `removed` печатается только после чтения пути с того хоста, где он живёт. Маркер резерва хранит прогон, pid и время: резерв устарел, только когда прогон уже не работает и маркер старше 2 ч (срока токена плана), и тогда `retain.sh` под тем же lock снимает его строкой `stale reservation of <sha> from <when> released` и может удалить релиз. Свежий резерв и резерв живого прогона уважаются; оставленные после STOP-AND-REPORT резервы защищают цель и предыдущий релиз, пока следующий успешный прогон не снимет их как устаревшие.

Записи env веба (`canterlot.env.<sha>`) идут за релизами веба. Запись остаётся, если её sha входит в сохранённый набор: свежие `RETAIN_COUNT`, цель ссылки `build`, релиз из `version.json` работающего Caddy и каждый `--keep`; каталог любого из них мог быть удалён прошлой чисткой, запись всё равно остаётся. Cutover передаёт в `--keep` в том числе `PREV_WEB_SHA` — ссылку `build` до flip, из которой возвращается PWA, — поэтому запись прежнего релиза цела и после удаления его каталога. Удаляется только точное имя `canterlot.env.<release id>`: живой `canterlot.env`, `.env` и любые другие файлы не трогаются. Каждое удаление идёт буквальным абсолютным путём под тем же `.deploy.lock` веба, и прямо перед `rm -f` заново проверяются имя, что запись не принадлежит build или релизу Caddy и что нет `.reserved.<sha>`.

Остаток `canterlot.env.<sha>.stage` — не запись релиза, а оборванная запись env. В репозитории и его истории нет кода, который её создаёт: текущий cutover пишет запись сразу `cat > canterlot.env.<sha>`, а `.stage`-каталоги (`releases/.stage-<sha>`, `/tmp/webstage-<sha>`) делает только `stage.sh`. Поэтому такие файлы остались от ручной или старой записи и не удалялись. `retain.sh` удаляет их под тем же web lock и только когда файл старше `ENV_STAGE_MIN_AGE` (по умолчанию 3600 с): шаг PWA занимает секунды, а возраст прикрывает писателя, который замок не брал. Молодой остаток и имена не по шаблону остаются.

### 11.6. Тесты

`scripts/deploy/tests/run.sh` — юнит-проверки `lib.sh` и контракт фейкового `pg_restore`, затем наборы **параллельно**, а рядом с ними фоном shellcheck, синтаксис python и статическая проверка `tests/pipe-lint.py` (итог каждой — `static-<имя>.status` и `static-<имя>.log` в каталоге логов; провал любой валит прогон, как провал набора) (каждый в своём `FAKE_ROOT`; `RUN_JOBS=N` ограничивает число, `RUN_SUITES="…"` выбирает наборы; лог каждого набора — в каталоге, который печатает прогон). Hermetic-стенд с подменёнными ssh/systemctl/docker/curl/psql/pg_dump/pg_restore/pvesh/vzdump и настоящими процессами сессий. Прогон встаёт в аренду `build`, если запущен сам по себе; под `scripts/check.sh` и `scripts/gate.sh` аренда уже взята.

Наборы запускаются не на каждой проверке: `scripts/check.sh --fast` включает их, только когда diff затронул `scripts/deploy/**`, `scripts/release.sh`, `scripts/check-proxy.sh`, `scripts/check-version.sh`, `scripts/lease.sh`, `scripts/publish-release.sh`, `scripts/compose/**` или `docker/compose/build-*.sh` (иначе строка `deploy: skipped`), а `scripts/gate.sh` — отдельным шагом между `check.sh --all --no-web` и `check-web.sh`, с diff от последнего тега `vX.Y.Z` (без тега — всегда). Выбор проверяет набор `changed` (`test-changed.sh`).

`pipe-lint.py` ловит классы ошибок, которые уже роняли прод: `cmd | head|grep -q|sed …q|awk …exit` под `pipefail` (SIGPIPE 141, 1.19.0); незащищённое `VAR="$(…)"` в цикле ожидания под `set -e` (1.18.0, 1.18.1); `[ … ] && break|continue` и `[ … ] && cmd` последней командой тела цикла (1.17.0); `source` исполняемого файла или точки входа (1.16.1); `pgrep -f`, `ps | grep <литерал>` и подстроку `*canterlot-worker*` по командной строке (1.16.0); любую пишущую команду в скриптах выката мимо `run_write` (иначе репетиция её выполнила бы). Подавление — комментарий `# lint: <правило>-ok <причина>`; `test-lint.sh` проверяет, что каждое правило ловит образец и молчит на исправленной форме.

Наборы: `changed` (выбор по diff), `lint`, `fastpath` (решение на настоящем git-репозитории: список прикладного кода — `fast`, версия в манифестах; всё вне списка — `rehearsed`; миграция добавлена, изменена, удалена, переименована, имя не-ASCII, `db.rs`, `main.rs` — `full`; ветка с 12-значным именем и объект-замена не подменяют цель; упавший или противоречивый классификатор, нет объекта, релиз не определён, обрыв ssh после ответа, ссылка без бинаря, расхождение процессов и PWA со ссылками — `full`), `fastcutover`, `fastguards` (только развилки `cutover.sh --fast` и `--skip-ct-backup`; то, что быстрый путь делает так же, как полный, — ворота, предпроверка, инвентарь, `pg_dump` с проверкой чтения, порядок команд, итог `done`, — проверяет второй проход счастливого пути в `cutover` по той же фикстуре; ни одного вызова vzdump, токен привязан к флагу, отказы до записи с кодом `fast_path_refused` и нулём резервов — обвязка, миграция, неизвестная ревизия, база позади бинаря, пропуск версии ниже максимума, dry-run и репетиция без токена, чужой чекаут; `migration_mismatch` и `db_identity`; дрейф базы во время предпроверки и перед стопом; flip вперёд из ожидаемого релиза; восстановление по фактам: сбой чтения дампа, чужой кластер, forward-only, печатаемый откат на фейковой базе; тексты STOP без vzdump), `release-fast` (`release.sh ship`: пути `fast`/`rehearsed`/`full`, `--full`, отказ в закрытую сторону, возврат к полному пути при отказе `cutover.sh` через настоящую связку, `--continue` после прерванного возврата, путь в логе, итоге и журнале, настоящий `spec_compat` после успешного прогрева, `--continue` на каждом пути; только развилки быстрого пути, общее с полным — в `release`), `release-signals` (сигналы `release.sh ship`: сигнал, ждущий при разборе `$(...)`, на команде с перенаправленным выводом и во время записи итога; отложенная остановка на боевом прогоне и публикации; служба, оставленная выкатом, не держит лог выпуска), `token` (2 часа, чужой релиз, чужой план, порча, старый суточный токен), `rehearse` (коды отказа `fail_codes`: чистая репетиция без кодов, блокировка CT `backup` — `vzdump_busy`, сессия в `starting` — `session_starting`, в `stopping` — `session_stopping`, прочее — `unknown`, провал проверки — `verify_*` (например, `verify_site`; `hard_failures` считает каждое чтение), отвергнутый токен — `token_expired`/`token_plan_changed`/`token_invalid` при `phase=token`; ничего не пишет, печатает каждую запись в новом порядке, `target-check` в общей предпроверке: несовпадение залитого каталога и база впереди цели — провал без токена, как в dry-run, сценарии ожидания старта, токен репетиции открывает боевой прогон того же плана, изменённый план и просроченный токен — отказ, провал репетиции без токена, shadow, файл результата), `cutover-guarantees` (счёт `hard_failures` вместе с отказами `verify.sh`, отказ дочернего скрипта мимо обработанного выхода — `unknown`, мягкие ошибки дочерних скриптов — без токена в dry-run и репетиции, сверка после vzdump в обе стороны: строка без супервизора и сиротская запись ownership — отказ до стопа, новая полноценная сессия — в снимок и в `spec_compat`, записанная сессия пропала или стартует новая во время vzdump и супервизор без строки после предпроверки — отказ до стопа, сессия ушла после стопа — рестарт воркера, после старта — жёсткий провал, если хаб её не усыплял; блок STOP в трёх состояниях фактов, сигнал во время итогового отчёта боевого прогона и репетиции), `cutover` и `cutover-signals` (на одном прогоне проверяется сразу несколько гарантий: второй проход счастливого пути идёт по `--fast` с теми же проверками исхода плюс развилки быстрого пути, отказ под блокировкой выката у `cutover.sh` и `rollback-db.sh`; STOP после flip печатает команду отката с тождеством кластера, и она же, запущенная дословно, отказывает на чужом кластере и чужой базе, а после сбоя `pg_restore` или `createdb` повторяется по записанной фазе; отчёт о `NRestarts` называет состояние службы диктовки; боевой путь в новом порядке: vzdump до стопа, повторные ворота и инвентарь после vzdump, стоп до pg_dump, flip хаба после проверки дампа, PWA после живого воркера и её мягкий сбой без остановки воркера; строки простоя; слияние чанков, обслуживание, пустой/нулевой `MainPID` при старте, `NRestarts`, `vzdump` без строки успеха, маленький дамп, сигналы и сбои на каждой сдвинутой границе, включая неоднозначный flip хаба; файл результата во всех статусах и при сигнале), `verify` (`EXPECT`, отключённый харнесс, убранный харнесс, поздний каталог, loopback-проба: старт/стоп/порт), `dryrun` (токен только при PASS, `EXPECT` против бинаря), `preflight`, `stage`, `retain`, `rollback-db`, `guardrails`, `invariants`, `site-env` (файл стенда перекрывает умолчания, явная переменная окружения — файл), `geoip` (путь из `canterlot-hub geoip path`, нет файла, свежий файл не трогается, старше 35 дней, неудача, хаб без пути и нечитаемый хаб — мягкие, репетиция только печатает), `speech` (служба диктовки: юнита нет, рестарт и health от имени хаба, цель без бинаря — стоп и выключение, health не ok и сокета нет, рестарт дольше предела, нет `speech.toml` и юнит выключен руками, виды WARN сбоев движка в журналах службы и хаба мягкие, dry-run и репетиция печатают шаги и не теряют токен (отчёт `STOP-AND-REPORT` с состоянием юнита — в `cutover`), `rollback-db.sh` на релиз без бинаря и с ним, `config-check.py` по примеру `speech.toml` из `docs/configuration.md` и по плохим файлам, мягкий preflight, `stage.sh` с бинарём и без), `check-proxy` (подменённые сайт и CLI хаба: JSON-401 хаба принят, `401` и `302` от Caddy и `X-Canterlot-Proxy-Leak` — провал, вход и выход по ссылке, адрес клиента, jar удалён, ссылка не напечатана). `release` (`release.sh`: `prepare` бампит все места и отказывает без записи CHANGES и при грязном дереве; предусловия `ship` — грязное дерево, не `main`, linked worktree, другая версия, нет/чужая/проваленная аттестация, значения примера в адресах выката и сборки, мало места, второй запуск под блокировкой; счастливый путь — фазы по порядку, состояние, журнал, итог `done`; мягкие ошибки держат публикацию, только диктовка — публикация и «pending»; провал `check-proxy` и публикации; переходный провал репетиции — один повтор, два — стоп, непереходный, сигнал, обрезанный файл — стоп сразу; провал боевого прогона не повторяется даже `--continue`; `STOP-AND-REPORT` без публикации с путём блока; `--continue` после провала сборки начинает со сборки, после начатого боевого прогона его не повторяет; отвергнутый до записи токен — свежая репетиция; `done` с сигналом или ненулевым кодом процесса не публикуется, и `--continue` тоже; недоступный журнал — код 4 без строки PASS, `--continue` дописывает только отчёт; каждая попытка своим итогом — отказ, отказ `--continue`, блокировка, сигнал до старта; прогрев сборки `spec_compat` на фазе сборки: один прогрев, его сбой не останавливает выпуск, TERM во время ожидания и сбой сборки убирают прогрев вместе с потомками; кейсы через настоящий `cutover.sh` на стенде cutover: счастливый путь после блокировки CT `backup` в первой репетиции и одного повтора, упавший после переходного кода preflight без повтора). Ожидания стенда событийные (супервизор ищется точным сканом `/proc`, а не `pgrep -f` с паузой), бинарь фейкового воркера собирается один раз на прогон. Опрос старта, остановки и журнала воркера на стенде идёт с шагом 0,05 с (`START_POLL`, `LIVE_POLL`; боевые умолчания 0,5 и 1 с не меняются, число опросов тоже), а `ps` подменённого гипервизора отбирает процессы своего стенда одним `grep` по окружениям, а не двумя процессами на строку. Зачистка кейса гасит SIGKILL только процессы кейса: каждую сессию `setsid`, начатую `spawn_session` (вместе с CLI, чей exe вне стенда, например цикл `SESSION_TOOL_CHURN`), процессы с exe внутри `FAKE_ROOT` и процессы с `FAKE_ROOT=<стенд>` в окружении; имена и образцы командных строк не используются. Затем она проверяет, что никого из них не осталось: процесс кейса, переживший зачистку, валит набор строкой `FAIL: processes started by the case outlived the teardown` (проверка самой зачистки — последний кейс `guardrails`).

Раздельную подготовку проверяют `release-split` (`prebuild`/`validate`/`stage`/`activate`: состояния `awaiting_compose`/`prepared`/`done`, неизменяемые доказательства, запрет публикации до `stage`, тег и versioned-образы только на `stage`, отсутствие сборки и E2E на `activate`, `--continue`, неоднозначный хаб) и `release-installer-window` (`compat-build`, `stable`, `stable-payload`, `window`). В том же прогоне статически проверяются `scripts/compose-e2e/test-list.sh` и `test-runner.py`, а `scripts/check.sh` по-прежнему зовёт `test-list.sh` при правках compose. Провал любой из этих проверок валит гейт.

### 11.7. Ранбук оператора (выкат следующего релиза)

Штатный путь — `scripts/release.sh` на машине воркера, в основном чекауте (не в worktree), на ветке `main`. Он делает тег, push, сборку, образы compose-установки (проверка, отправка в реестр проекта и копия в `ghcr.io`), stage, репетицию (если путь её требует), боевой прогон, приёмку прокси без входа, публикацию, перевод `latest` у образов и раздел журнала; Opus-сессия и шаги оркестратора между фазами не нужны. Ручной путь ниже — запасной.

1. **Запись CHANGES.** Оркестратор пишет руками раздел `.. _vX.Y.Z:` / `X.Y.Z — ДД.ММ.ГГГГ` в `CHANGES.rst` (текст для человека, §«Версионирование»).
2. **Бамп.** `scripts/release.sh prepare X.Y.Z` — версия в `[workspace.package]` `Cargo.toml`, `web/package.json`, `info.version` в `docs/api/openapi.json`, бейдж и строка «Текущая версия — X.Y.Z.» в `README.md`, затем `cargo update -w --offline` и `scripts/check-version.sh`; коммит «Выпустить версию X.Y.Z» вместе с `CHANGES.rst`. Отказ без записи `X.Y.Z` в `CHANGES.rst` и при любых изменениях дерева, кроме изменённого `CHANGES.rst` (новые, удалённые и неотслеживаемые файлы — тоже отказ). Ничего не пушит; при провале `cargo update` или `check-version.sh` бамп возвращается к HEAD, запись CHANGES остаётся.
3. **Гейт.** `scripts/gate.sh` на этом коммите; при полном успехе и чистом дереве на том же SHA он пишет аттестацию `.superpowers/gate/<полный sha>.ok`. Гейт запускает наборы `scripts/deploy/tests/run.sh` отдельным шагом между `check.sh --all --no-web` и `check-web.sh`, только если с последнего тега `vX.Y.Z` менялась обвязка выката; в аттестацию идёт `deploy_exit=0` или `deploy_exit=skipped`. Провал гейта оставляет в `.superpowers/gate/<sha8>/state.tsv` идентичности упавших тестов; `scripts/gate.sh --rerun-failed` на том же коммите и чистом дереве перезапускает только их (наборы — по именам), прошедшие шаги не трогая, и не более одного раза на тест. Аттестация после такого перезапуска помимо обычных ключей содержит `rerun_of` и `flaky=`; `release.sh ship` принимает её без изменений. Гейт можно снять на раннере: `scripts/gate.sh --runner auto|<машина>` отправляет его через `canterlot-worker job run`, а аттестацию на VM пишет сам, в том же формате плюс строка `runner=<машина>`, только по собранному `result.txt` и `state.tsv` на этом sha (`docs/development.md`, «Гейт на раннере»); `release.sh ship` принимает и её без изменений. Из сессии агента `job run` недоступен: гейт ставится через `job_run` (`scripts/gate/runner-gate.sh <sha>`, `outputs .gate-out`, без `env`), а после успешной задачи `scripts/gate.sh --from-job <id>` пишет аттестацию с `source=job` (там же, «Гейт на раннере из сессии агента»).
4. **Выпуск.** `scripts/release.sh ship X.Y.Z` — оркестратор запускает его в фоне (`run_in_background`) и читает итог; правило «никаких запусков сессий во время выката» остаётся. Ход пишется в `.superpowers/deploy/release-X.Y.Z.log`, пройденные фазы — в `release-X.Y.Z.state`, итог каждой попытки — в свой `release-X.Y.Z.attempt-N.result`, а `release-X.Y.Z.result` — ссылка на итог последней попытки; логи фаз лежат рядом (`build-X.Y.Z.log`, `stage-X.Y.Z.log`, `rehearsal-X.Y.Z-N.{log,result}`, `cutover-X.Y.Z-N.{log,result}`, `check-proxy-X.Y.Z.log`, `publish-X.Y.Z.log`). Конец — строка `release PASS: …` (код 0), `release STOP (<статус>): <причина>` (код 1) или `release REPORTING FAILED: …` (код 4: не записались журнал, состояние или итог; исход выпуска — в строке и в том, что записалось).

**Предусловия** (любое не выполнено — `REFUSED`, код 2, ничего не начато): одна блокировка на чекаут (`flock` на `.superpowers/deploy/release.lock`; второй запуск, пока первый или его `cutover.sh` жив, — код 3, итог `blocked`); основной чекаут на `main`, дерево чистое, версия HEAD равна `X.Y.Z`, `check-version.sh` проходит; аттестация гейта ровно для HEAD (`sha=` внутри совпадает, все `*_exit=0`, допускается `deploy_exit=skipped`); действующие значения стенда (`source scripts/deploy/deploy.conf`: `SITE_ORIGIN`, `WSS_ORIGIN`, `SITE_CODES`, `HUB_IP` и сборочные `CANTERLOT_SITE_ORIGIN`, `CANTERLOT_WSS_ORIGIN`) не содержат `example.com`, `192.0.2.`, `198.51.100.`, `203.0.113.` — в отказе печатаются только имена ключей; свободно не меньше `RELEASE_MIN_FREE_MB` (10240) МБ под чекаутом и под `$HOME`; пока фаза `compose-check` не пройдена, есть `docker`, `jq`, `python3`, `node`, `espeak-ng`, `regctl` и `gh` (без них выпуск встал бы уже после тега и push); пока не пройдена `promote`, лежит непустой файл токена Forgejo (`FORGEJO_TOKEN_FILE`, по умолчанию `~/.config/forgejo/canterlot-release.token`); пока не пройдена `push-images`, у токена активной учётной записи `gh` есть право `write:packages` и `gh api user --jq .login` даёт годное имя пользователя (иначе `REFUSED` до тега, с командой `gh auth refresh -s write:packages`). При старте SHA HEAD закрепляется в состоянии и сверяется (вместе с веткой и чистотой дерева) перед каждой фазой.

**Путь выпуска** (§11.1, «Быстрый путь»). Перед репетицией `ship` спрашивает `scripts/deploy/fastpath.sh <sha12> --source <чекаут>` и выбирает один из трёх путей. `fast`: фаза `rehearsal` получает статус `skipped`, боевой прогон — `cutover.sh --execute <sha> --fast` (токена нет), vzdump не снимается. `rehearsed`: репетиция и боевой прогон идут с `--skip-ct-backup`. `full`: как раньше. `--full` (в любом порядке с `--continue`) всегда выбирает `full`. Отказ в закрытую сторону: `fastpath.sh` упал, не напечатал разборчивого и согласованного ответа — `full`. Если `cutover.sh` сам не согласился с `fast`/`--skip-ct-backup` до первой записи (`refused`, `phase=eligibility`, код `fast_path_refused`: версия бинаря, которой нет в базе, сменившийся развёрнутый релиз), `ship` один раз делает свежую полную репетицию и боевой прогон по токену; путь в итоге становится `full`. Доказанный отказ и решение «полный путь» сохраняются одной записью состояния (`phase_execute=refused_fast`, `route_fallback=yes`); остаток прерванной старой записи (`execute=started` при проверенном файле результата отказа) `--continue` распознаёт и восстанавливает. После этого `--continue` начинает со свежей полной репетиции, не пересчитывает быстрый путь и не повторяет боевой прогон. Выбранный путь и причины печатаются одной строкой `release path: …` в логе, пишутся в файл итога (`path`, `path_reasons`, `rehearsal_skipped`, `vzdump_skipped`), в состояние (`route_*`) и в раздел журнала строкой `Path:`. Фаза `build` параллельно собирает тестовый бинарь `spec_compat` (`cargo test --locked -p canterlot-worker --all-features --test it --no-run` в чекауте, тот же `target`, что у `preflight.sh`): сама проверка не пропускается, её по-прежнему запускает предпроверка cutover, но компиляция уже сделана; прогрев идёт отдельным сеансом и при сбое сборки, при сигнале во время ожидания и на любом выходе отменяется и убирается; сбой прогрева выпуск не останавливает (в логе `warm-up of the spec_compat build failed`, предпроверка соберёт сама). Повторное использование `target` гейта или сборки релиза безопасным не признано: гейт собирает тесты всего workspace (`nextest --workspace --all-features`), а предпроверка — один пакет с его `--all-features`, и набор фич зависимостей, а с ним отпечатки cargo, у них различаются; сборка релиза идёт в docker в release-профиле. До начала боевого прогона каждый запуск, в том числе `--continue`, решает путь заново (развёрнутый релиз мог смениться); после начала путь берётся из состояния и боевой прогон не повторяется на любом пути.

**Принятый хост установщика.** Если на хосте хаба есть `/etc/canterlot/install.toml`, ship выбирает backend `installer`; отсутствие установщика подтверждается только явным ответом хоста (сбой ssh — не доказательство отсутствия, тогда `REFUSED`). Нативный режим включается только явным `CANTERLOT_DEPLOY_BACKEND=native` в `site.env`: одного отсутствия `install.toml` при чужих маркерах установщика недостаточно. Backend пишется в состояние вместе с SHA до тега; сохранённое состояние другого backend и старая запись без backend на принятом хосте отвергаются. Нативный `stage.sh`, fastpath, репетиция, `cutover.sh` и SQL по нативной базе в этом backend не запускаются.

Перед тегом read-only проверка читает `install.toml` и записи операций: root на хабе, hub-only (без совмещённого воркера, иначе `canterlot update` обновил бы и его), `external` TLS, ожидаемые `origin`/`grpc_endpoint`, завершённый `adopt`, нет незавершённых операций и `NeedsOwner`, нет существующих каталогов цели (`releases/X.Y.Z` хаба, PWA и CLI; висячая ссылка тоже отказ), место под дамп и базу, живую готовность отдельного воркера. Живые привязанные исполнения разрешены: снимается снимок id, `attached`, пути и sha256 каждого сопровождения, по каждому различному бинарю идёт `spec_compat`; после перезапуска требуется тот же набор с теми же бинарями. Оболочки `job-shim`, чужие сопровождения и активные задачи отвергаются. `KillMode=process`, точный `MainPID`, его `/proc/<pid>/exe` из выбранного релиза и хеш проверяются до и после; привязанное сопровождение может находиться внутри cgroup юнита (KillMode=process его сохраняет), а standalone-вызов — только вне её; job-shim и чужое сопровождение отвергаются. Готовность доказывают последняя строка журнала текущего запуска юнита (`state="live"`), строка `machines` в базе установщика (`available` и свежий `reported_at`) и каталог возможностей/харнессов против `EXPECT` с теми же условными правилами и включёнными таблицами, что у `verify.sh`; `connected_since` — начало соединения, а не heartbeat, и сам по себе ничего не решает. Снимок PBS здесь ещё не требуется. Установленная утилита хаба закрепляется доверенным `INSTALLER_CTL_SHA256` из site.env: без него или при расхождении — `REFUSED` до тега. Значение берут из проверенной сборки (`scripts/deploy/installer.sh identity` печатает `ctl_sha256`); после законного обновления CLI его меняют в site.env. Утилита не имеет флага `--version`, поэтому закрепляются разрешённый путь и sha256 файла.

После `stage-assets` фаза `payload` замораживает точный `publish/`: ровно 12 файлов, обычные файлы без ссылок и чужих имён, внутренний `SHA256SUMS`, `assets.inventory` и внешний `SHA256SUMS` совпадают, архивы содержат нужные бинарники, а `_app/version.json` PWA называет SHA12. Манифест пишется в `.superpowers/deploy/installer-X.Y.Z/payload.manifest`. Фаза `stage-installer` переносит ровно эти файлы в `/var/lib/canterlot/staging/installer-<sha12>` и сверяет имена, права и sha256 на хосте; существующий несовпадающий каталог не перезаписывается.

`ship` запускают от обычного пользователя воркера, не от root: обновление воркера идёт от его учётной записи. Непосредственно перед `hub-update` берётся свежий `vzdump` CT с заметкой `pre-<sha12>-<время>` и ожидается проверка PBS именно этого снимка (`INSTALLER_SNAPSHOT_WAIT_S`); `failed` или нечитаемый ответ — отказ без отправки, повтор после таймаута ждёт тот же записанный снимок, а не снимает второй. Занятая блокировка CT отвергает окно. После снимка изменяемые проверки читаются заново. Затем `hub-update` вызывает `/usr/local/bin/canterlot update --version X.Y.Z --from-dir /var/lib/canterlot/staging/installer-<sha12>` на хабе (root), `worker-update` — доверенную утилиту целевого выпуска, распакованную из `publish/canterlot-X.Y.Z-x86_64-linux.tar.gz`, с теми же аргументами и `--from-dir <dist>/<sha12>/publish`, от обычного пользователя воркера и только после того, как воркер увидел новый хаб. Флагов `--force`, `--worker-only` и `--hub-chain` нет: воркер без `previous` (старая раскладка `releases/<sha12>`) всё равно обязан записать фазы `switch` и `verify`. Перед каждым вызовом повторяются изменяемые проверки (записи операций, CLI, живые версии, свежесть снимка, отсутствие работы), а после — читаются записи операций целиком: ровно одна новая `Update`, ожидаемая цель, `phase=done`, `result=Done`, чистые `details`, для хаба `Admitted`, проверенный дамп и неизменный `installation_id`. Проверяются также новая ссылка `current`, sha256 установленных бинарей, PID и монтирование контейнера хаба, probe, порты публикации, версия PWA в контейнере, старые чанки и сокет диктовки; нативная диктовка и отдельный раннер не трогаются.

Исход операции записывается в состояние (`hub_exit`, `worker_exit`, `*_dispatched`, `hub_record`, `worker_record`). Отказ до отправки (`dispatched=no`, код 2) ничего не меняет, `--continue` может повторить после исправления. Достоверный отказ после отправки (код 1) — `installer_update_failed` и никогда не повторяется автоматически. Пропавший ответ, обрыв ssh или сигнал без записанного кода — `installer_unknown`; даже совпадающая запись `Done` не делает повтор безопасным. В обоих случаях прод не откатывается shell-командами: оператор сверяет записи, ссылки и стек, при необходимости доводит `canterlot update` вручную, и только затем продолжает или начинает новый выпуск. `--continue` после `hub-update=done` не требует, чтобы цель была новее живого хаба; перед публикацией read-only `live` заново сверяет payload, ссылки, записи и статус воркера. Негативная проверка прокси идёт и в фазе `proxy`, и ещё раз прямо перед публикацией; автоматические пробы вызывают `check-proxy.sh <origin>` без флагов, `--positive --installer` — только чек-лист владельца. `--positive` ship не вызывает. Положительную проверку со входом (`scripts/check-proxy.sh <origin> --positive --installer`, внутри — `auth recovery-link --minutes 5` в контейнере хаба) запускает только оркестратор после `release PASS`; ссылку входа в лог выпуска не печатают, а tracing и секреты в вывод не попадают.

**Управляемый путь для установок 1.83.0 и новее.** Если проверенная установленная версия хаба (`hub_previous`, сверяемая с живым хабом) не ниже `1.83.0`, окно и отправка идут через `installer-maintenance.py`. В нераздельном `ship` фаза `payload` один раз готовит `compat-build`, `stable` и `stable-payload` (без традиционного `preflight.facts`), затем `stage-installer` после staging выполняет `window --with-backup` и закрепляет `window_sha256` в состоянии; `hub-update` передаёт этот SHA в `hub` и перед существующей командой `canterlot update` проходит helper `handoff` под блокировкой сессии. Установленная `1.82.0 -> 1.83.0` и более старые установки сохраняют прежний путь без `stable.facts`; повторный `--continue` после `payload` не перезаписывает закреплённые файлы. В раздельном пути окно остаётся на `activate`, а состояние обслуживания хранится в `installer-X.Y.Z/maintenance` и переживает новые `window-N`; новое окно не копирует старый снимок, helper заново сверяет ту же точную операцию и свежесть пина. Окно сначала закрывает допуск и ждёт тишину (`snapshot-prepare`), затем проверяет локальную активность процессов и только после этого делает ровно один снимок (`snapshot-capture`). Отсутствие или порча закреплённых фактов, устаревший `stable.facts`, несовпадение идентичностей, недоступный RPC, сбой PBS, занятое место или прерванное/чужое состояние не открывают запасной путь. Отказ до намерения передачи (код 2 без маркера `dispatched=yes`) не отправляет обновление и может быть повторён после устранения причины по прежним правилам; неопределённость, потерянный ответ, `status_phase_intent`, `coordinator_handoff_intent_recorded`, неожиданный сбой после возможного намерения или уже записанное намерение дают код 3, не запускают обновление и не повторяются. После намерения удержание очереди остаётся закрытым до явной сверки: `abort`/`release` helper по-прежнему допустимы только до намерения. После фактического обновления и проверки хаба и несущего воркера (целевые записи операций, payload, живая идентичность и полный `build_identity`, связанный с исходным пином) `phase_worker_update` вызывает `installer.sh reconcile` до публикации. Helper под блокировкой сессии проверяет неизменный `snapshot.json`, точный `pin` и `status`, сохраняет намерение сверки, отправляет `reconcile_handoff` с `updated`, затем сверяет `released: true` и точную терминальную запись `last_reconciled`, и только после этого сохраняет `reconciled_updated`. Частичное снятие, отказ, потерянный ответ или противоречие оставляют фазу `started`, результат `installer_unknown` и не допускают `proxy`, публикацию или `latest`; повтор `scripts/release.sh ship X.Y.Z --continue` (в раздельном пути `scripts/release.sh activate X.Y.Z --continue`) повторяет только точную сверку без обновления, бэкапа, намерения передачи или `dispatch_handoff`. Проверки `installer_verify_live` и `installer.sh live` перед публикацией и `latest` требуют подтверждённого `reconciled_updated` и отвергают откат.

Если локальный откат хаба уже записан (`RolledBack`/`done`) и удержание осталось закрытым, отдельная явная команда `scripts/deploy/installer.sh reconcile-rollback --dist DIR --session SESSION --version X.Y.Z --sha12 SHA12 --origin URL` (в раздельном пути добавьте `--maintenance-dir "$CANTERLOT_RELEASE_DIR/installer-X.Y.Z/maintenance"` и укажите окно `window-N` в `--session`) проверяет закреплённые факты, установленную пару на прежней версии, фактическую запись операции, точные цель и прежнюю версию, OID исходной базы по закреплённому снимку, OID восстановленной базы по записи и живой базе, дамп и границу очереди по всем десяти таблицам и только затем выполняет точную сверку `rolled_back`. Она не запускает откат, восстановление базы, PBS, обновление или публикацию. При отсутствии или расхождении свидетельств команда не подтверждает освобождение очереди. Проверьте свидетельства и повторите ту же команду. После успешной сверки очередь работает на прежней версии. Выпуск остаётся в состоянии `installer_update_failed`, и `--continue` его не публикует и не повторяет.

При обновлении утилита `canterlot` может переключить ссылку на новую версию ещё до запуска нового хаба. Откат хаба и базы оставляет эту ссылку на месте. Для сверки не нужно вручную возвращать прежнюю утилиту. Путь самой ссылки должен совпадать с закреплённым. После раскрытия всех ссылок сверка принимает только прежний путь с закреплённой контрольной суммой SHA-256 или `/opt/canterlot/ctl/X.Y.Z/canterlot` с SHA-256 утилиты из проверенного выпуска X.Y.Z.

Если после отправки запроса пропал ответ или прервалась его запись, повторите ту же команду с исходным каталогом сеанса. Пока база хранит удержание, требуется полное совпадение очереди. Запись в истории хаба появляется ещё до завершения освобождения, поэтому одной этой записи недостаточно. После освобождения очередь уже изменилась. В этом случае повтор возможен только при совпадении сохранённого намерения, записи отката, окна, квитанции, строки обслуживания в состоянии `reconciled` с исходом `rolled_back` и истории хаба. Команда повторяет только сверку и требует ответа `released=true`. Если успех уже записан локально, команда заново проверяет свидетельства и статус хаба без повторной отправки запроса на освобождение.

**Локальный откат базы при управляемом обновлении.** Если удерживаемая операция обслуживания активна, `canterlot update` до первой остановки сверяет внешнюю запись `maintenance-external-operation.json` и удерживаемый запрет в БД по правилам хаба (установка, поколение восстановления, раунд, операция, координатор, одна несущая, упорядоченный состав с точным `scope_digest`, допустимое нулевое поколение допуска, квитанция и попытка, история отмены, цель). Доказательство хранится вне заменяемой БД в записи операции ctl и связывает операцию, `scope_digest`, sha256 проверенной записи, OID исходной `canterlot`, sha256 дампа и детерминированную границу очереди (задачи владельца без ключа, отмена, команды/попытки, ожидания, сроки, входы/выходы, обслуживание); наружу идут только счётчики, ключи-идентификаторы и sha256, без приватных полей снимка. Перед обменом имён от писателей и новых подключений блокируются обе стороны — живая база и восстановленная копия — запрет подключений выдаётся отдельным административным `psql` к `postgres` с проверкой точных OID и подтверждением `datallowconn=false` из исходного сеанса, затем обмен идёт одной транзакцией с повторной проверкой OID; границы обеих сторон должны точно совпасть с доказательством. Иначе обмен запрещается, живой источник, копия и дамп сохраняются, удержание остаётся, прежний хаб не запускается, а в ручных шагах перечисляются таблицы и ключи для сверки. Повтор после прерывания или потерянного ответа сверяет OID, может открыть только доказанную сторону для проверки, снова берёт запрет и повторяет сверки; незнакомые имена и OID не меняются, ошибки доступа не игнорируются. Успешный обмен оставляет мигрированную базу как `failed`, восстанавливает копию как `canterlot` и возвращает прежний хаб в удерживаемом состоянии B; удержание не снимается. До публикации `admit` свидетельство проверяется закрыто, а после начатого `admit` и в `post` сбой его чтения не останавливает уже работающий хаб. Полный откат хоста/PBS восстанавливает и локальные файлы, поэтому остаётся отдельной границей и требует независимой сверки носителя до выдачи; восстановление PBS, снятие удержаний и новые раунды в этот срез не входят. Установки без активной управляемой операции и путь `1.82.0 -> 1.83.0` сохраняют прежний откат.

**Фазы** по порядку: `tag` (`git tag -s vX.Y.Z -m "Версия X.Y.Z"`; тег уже на этом SHA — пропуск, на другом — стоп) → `push` (`git push --atomic origin main vX.Y.Z`; origin уже на этом SHA — пропуск) → `build` (`build-release.sh vX.Y.Z --local`; готовый dist этого SHA — пропуск, неполный каталог — стоп с просьбой убрать его руками) → `dist` (`SHA256SUMS`, `source=<полный sha>`, `EXPECT` с `format=1`) → `images`, `scan`, `compose-check`, `push-images`, `stage-assets` (ниже, «Образы compose-установки») → на нативном backend `stage` (`stage.sh`, конец `staged <sha> everywhere`) → `rehearsal` (`cutover.sh --rehearse --result …`; на пути `fast` — `skipped`) → `execute` (`cutover.sh --execute <sha> --confirm <token из файла результата репетиции> --result …`; на пути `fast` — `--fast` вместо `--confirm`); на backend `installer` вместо них `payload`, `stage-installer`, `hub-update`, `worker-update` (выше) → `proxy` (`check-proxy.sh <SITE_ORIGIN> [--installer]`, только без входа) → `publish` (`publish-release.sh vX.Y.Z`) → `promote` (`latest` у пяти образов) → `journal` (раздел в `.superpowers/deploy/pilot-deploy-log.md`, чек-лист владельца на экран).

**Образы compose-установки.** Пять образов `canterlot-{hub,web,worker,speech,updater}:X.Y.Z` публикуются в двух реестрах с одними и теми же манифестами и digest: основной — `git.fenicu.com/fenicu` (реестр Forgejo проекта, выпуск появляется там первым), зеркало — `ghcr.io/fenicu`, из него по умолчанию берёт образы `compose.yaml`. Это тот же порядок, что и у файлов выпуска: сначала Forgejo, затем GitHub. Образы проходят пять фаз до боевого прогона; любая остановка здесь — `failed_before_cutover`, прод не тронут, `--continue` продолжает с незавершённой фазы. Флага, который пропускал бы эти фазы (в том числе для срочного исправления), нет.

- `images`: `docker/compose/build-images.sh <dist> X.Y.Z`; id образов — в состоянии (`image_<имя>_id`) и в `.superpowers/deploy/images-X.Y.Z.json`.
- `scan`: `scripts/compose/scan-layers.py` по id всех пяти образов, каждый слой; любая находка (агентский CLI, кэш npm, архив пакета) или нечитаемый слой — стоп. Docker CLI разрешён только образу `updater`: остальные сканируются без этого исключения.
- `compose-check`: `scripts/compose-e2e/run.sh --images <images.json> --report <compose-e2e-X.Y.Z.json>` под арендой `gate` (`compose-e2e`; стенд сам её не берёт); дальше идёт только при коде 0. Нет скрипта в коммите — стоп. Сначала образ модели диктовки по умолчанию тянется без входа (`docker pull` со своим пустым конфигом), чтобы стенд не зависел от чьего-то `docker login`; отказ — стоп со ссылкой на настройки пакета. Для случаев обновления берётся последний опубликованный выпуск GitHub ниже `X.Y.Z` с `compose.yaml`: его образы тянутся без входа из `ghcr.io/fenicu` по digest из этого файла (у выпуска до updater этого образа нет: для общего рендера берётся образ кандидата, прежние файлы его не используют), их локальные id пишутся в `images-X.Y.Z.previous.json` и передаются `--previous-images`. Пока таких выпусков нет (первый compose-выпуск), вместо этого передаётся `--allow-skip update_between_releases --allow-skip update_retry_after_failure`. Не удалось узнать прежний выпуск или скачать его образы — стоп, а не пропуск.
- `push-images`: отправляет образы в `git.fenicu.com/fenicu` по записанным id — ровно те, что прошли проверки. Перед входом в реестр ещё раз проверяет, что у токена активной учётной записи `gh` есть право `write:packages` (иначе стоп с командой `gh auth refresh -s write:packages`) и `gh api user --jq .login` даёт годное имя: токен мог смениться после предусловий. Отказ Forgejo в праве (отправка или чтение) — стоп с напоминанием: токену из `FORGEJO_TOKEN_FILE` нужен `write:package` кроме `write:repository`. Если тег `X.Y.Z` уже есть, а digest не записан (прерывание после отправки), он принимается только когда это тот же образ (digest манифеста или config равен записанному id) и тогда не отправляется заново; чужой образ под этим тегом — стоп, без перезаписи. Отказ реестра в чтении считается отсутствием тега, только если GitHub отвечает, что пакета нет; недоступный реестр — стоп. Пропавший локальный образ возвращают ровно тем же (`docker load`) и делают `--continue`; пересборка даёт другой id — тогда выпускают следующий патч. Файл состояния в сторону не убирают: в нём digest уже отправленных образов. Отказ `denied` на отправке повторяется ровно один раз: на первой отправке в ещё не созданный пакет GHCR принимает слои, отказывает на манифесте и пускает повтор. Digest манифеста берётся из вывода самого `docker push`, сверяется с тем, что отдаёт реестр по тегу (`regctl image digest`), и только при совпадении пишется в `image_<имя>_digest`. Затем те же манифесты копируются в `ghcr.io/fenicu` (`regctl image copy <образ>@<digest>`), digest зеркала читается из реестра и обязан быть равен основному: он пишется в `image_<имя>_mirror_digest`, расхождение — стоп. Уже существующий тег в зеркале принимается только с тем же digest и никогда не перезаписывается; отказ `denied` копии повторяется один раз, как и у отправки. `latest` здесь не ставится.
- `stage-assets`: сначала проверяет, что образ модели диктовки по умолчанию из `docker/compose/speech/speech-models.json` есть в обоих реестрах (`regctl manifest head`; нет — стоп, опубликовать его `scripts/speech/publish-model-image.sh --package <каталог> --push`). Потом без всяких учётных данных (пустые `HOME` и конфиги `docker` и `regctl`) спрашивает в обоих реестрах манифесты пяти образов по записанным digest и образа модели: `compose.yaml` выпуска тянет их без входа. Недоступный образ — стоп (`failed_before_cutover`) с их списком и ссылками, где менять видимость: у GHCR — `https://github.com/users/fenicu/packages/container/<пакет>/settings`, а в Forgejo пакет виден так же, как его владелец (`https://git.fenicu.com/fenicu/-/packages`). После этого — `--continue`. Затем `scripts/compose/release-assets.sh` — только если у всех архивов, `install.sh` и CSP есть строки и в `publish/SHA256SUMS`, и в `SHA256SUMS` dist, — кладёт в `publish/` `compose.yaml`, `compose.grpc.yaml`, `compose.sandbox.yaml`, `compose.updater.yaml` и `env.example` с образами `${CANTERLOT_REGISTRY:-ghcr.io/fenicu}/canterlot-<имя>@<digest>`, переписывает сначала `publish/SHA256SUMS` (все файлы выпуска), потом `SHA256SUMS` всего dist и составляет `assets.inventory` — по одному имени файла выпуска на строку.

`promote` — единственное место, где двигается `latest`: после публикации выпуска. В `git.fenicu.com` пишет только `docker`: на загрузки `regctl` реестр за Caddy отвечает `416`, поэтому там `latest` ставится `docker tag` проверенного образа и `docker push`, а в `ghcr.io` — `regctl image copy <образ>@<digest> <образ>:latest`; оба тега обязаны указывать на digest выпуска. Его сбой — `promote_failed`: выпуск опубликован, `--continue` повторяет только перевод. Если `--continue` идёт после `push-images`, а `latest` ещё не переведён, digest каждого тега `X.Y.Z` в обоих реестрах сверяется с записанным; расхождение — отказ (до боевого прогона `failed_before_cutover`, после — `stopped_before_publish` или `promote_failed`). Вход в `git.fenicu.com` — под именем из `CANTERLOT_FORGEJO_USER` (по умолчанию `Fenicu`; у API оно не спрашивается, `read:user` токену не дан) токеном из `FORGEJO_TOKEN_FILE` (тот же файл, что у `publish-release.sh`), в `ghcr.io` — токеном `gh` владельца под именем пользователя `gh` (`gh api user`): оба идут только по конвейеру в `docker login` и `regctl registry login` со своими временными конфигами (в `XDG_RUNTIME_DIR`, другой каталог — `CANTERLOT_RELEASE_SECRET_DIR`); после фазы, в том числе остановленной, — `docker logout` из этого конфига и удаление каталога. В аргументы, лог и `~/.docker` пользователя токены не попадают, а его собственные входы в реестры не меняются.

**Один раз руками.** До первого такого выпуска владелец даёт `gh` право `write:packages`, токену Forgejo — `write:package` кроме `write:repository`, а оркестратор публикует образ модели диктовки в оба реестра (`publish-model-image.sh --push`, под своим входом docker). Пакеты `canterlot-{hub,web,worker,speech,updater}` до первого выпуска не существуют: они появляются закрытыми при его `push-images`. Поэтому первый выпуск останавливается на `stage-assets`, прод ещё не тронут; пока он ждёт, владелец открывает ссылки из сообщения, делает пакеты (и `canterlot-speech-model`) публичными, после чего выпуск продолжают `--continue`. Это нужно один раз на пакет. В `git.fenicu.com` отдельной видимости у пакета нет: образы открыты, пока открыт владелец `fenicu`. На машине выпуска нужны `docker` с compose, `regctl`, `gh`, `jq`, `python3`, `node` и `espeak-ng`.

**Правило публикации.** Только при согласованном итоге боевого прогона — `status=done`, `exit_code=0` и пустой `signal` в файле результата cutover, настоящий код выхода процесса `cutover.sh` 0 (он сохраняется в состоянии как `execute_exit`, у репетиции — `rehearsal_exit`) — и при `soft_failures=0` и прошедшем `check-proxy.sh`. Несогласованный `done` (например, код 143 или `signal=TERM` при `status=done`) — стоп до публикации (`stopped_before_publish`, фаза `execute` = `inconsistent`), и `--continue` его не публикует. Репетиция даёт токен боевому прогону по тому же правилу (`status=pass`, `exit_code=0`, код процесса 0, без сигнала). Мягкие ошибки диктовки (`speech_soft_failures`) публикацию не держат и попадают в журнал как «pending». Иначе — стоп до публикации (`stopped_before_publish`) с причиной; после разбора владельцем публикуют руками `scripts/publish-release.sh vX.Y.Z`.

**Повторы** (решение владельца по ревью, V6). Повторяется только целиком свежая репетиция, один раз, через `RELEASE_RETRY_DELAY` (120) с, и только если её файл результата полный, без сигнала, а каждый код в `fail_codes` переходный: `session_starting` (сессия стартует, строка `created`/`starting`) или `vzdump_busy` (идёт `vzdump`, блокировка CT `backup`). Любой другой код (`hub_readyz`, `backup_window`, `ct_locked`, `session_stopping`, `unknown`…), пустой список кодов, сигнал, обрезанный или отсутствующий файл результата — стоп сразу. Боевой прогон не повторяется никогда, кроме доказанных отказов до любой записи: токен отвергнут (`status=refused`, `phase=token`, коды только `token_expired`/`token_plan_changed`, `vzdump_done=no`, `worker_stopped=no`) — одна свежая репетиция и боевой прогон с её токеном; ворота чтения — по `--continue`, см. «Перезапуск».

**Перезапуск.** Второй `ship X.Y.Z` без `--continue` печатает сохранённое состояние и выходит (код 3). `ship X.Y.Z --continue` проверяет предусловия заново (HEAD обязан быть закреплённым SHA) и продолжает с первой незавершённой фазы: `tag` и `push` распознают «уже сделано на этом SHA», `build`, `images`, `scan`, `compose-check`, `push-images`, `stage-assets`, `stage`, `proxy`, `publish`, `promote` повторяемы, репетиция всегда свежая (токен живёт 2 часа). Как только фаза `execute` начата (она отмечается в состоянии до запуска `cutover.sh`), `--continue` её не повторяет: при `status=done` в файле результата cutover он дочитывает `proxy`, `publish`, `promote` и журнал, иначе (в том числе при несогласованном `done`) печатает статус и путь блока `STOP-AND-REPORT` и выходит с кодом 1 (итог попытки `continue_refused`). Исключение — доказанный отказ боевого прогона на воротах чтения до любой записи: файл результата полный, `status=refused`, `phase=preflight`, `vzdump_done=no`, `worker_stopped=no`, `hub_flipped=no`, `signal` пуст. Такой отказ `--continue` повторяет свежей репетицией и боевым прогоном, сохраняя путь выпуска, выбранный до первого прогона (на быстром пути репетиции нет); счётчик `execute_readgate_retries` в состоянии растёт, после двух таких повторов `--continue` снова отказывает с `continue_refused`. Любой другой отказ или сбой боевого прогона по-прежнему не повторяется. После сбоя отчётности (код 4) `--continue` повторяет только отчёт: фаза `journal` отмечается сделанной лишь после записанного раздела журнала, а пройденные фазы не повторяются.

**Попытки.** Каждый запуск `ship` — своя попытка с номером N (первый свободный, файл создаётся эксклюзивно): итог пишется в `release-X.Y.Z.attempt-N.result` и только потом ссылка `release-X.Y.Z.result` переводится на него, так что итоги прошлых попыток не перезаписываются никогда. Это касается и попыток, не дошедших до старта: отказ предусловий (`refused`, в том числе при `--continue`), занятая блокировка (`blocked`), сохранённое состояние без `--continue` (`state_exists`), сигнал до старта (`interrupted`). Номера `rehearsal-X.Y.Z-N.{log,result}` и `cutover-X.Y.Z-N.{log,result}` продолжаются за самым большим уже лежащим файлом: даже если state-файл убрали в сторону и запустили `ship` заново, прошлые файлы не перезаписываются. Каждая такая попытка, кроме своего итога, оставляет в журнале короткую запись `### release.sh ship X.Y.Z[ --continue] attempt N: <статус> (exit <код>), <время> UTC` с причиной и путями итога и лога.

**Итог** `release-X.Y.Z.result` — строки `ключ=значение`, `format=1`:

| ключ | значение |
|---|---|
| `attempt` | номер попытки N (файл `release-X.Y.Z.attempt-N.result`) |
| `backend` | `native` или `installer`; выбран до тега и записан в состояние |
| `installer_hub_record`, `installer_worker_record` | id записей `Update`, по которым проверены обе операции |
| `installer_hub_exit`, `installer_worker_exit` | коды выхода `canterlot update`; пусто — команда не возвращалась |
| `installer_stage_dir`, `installer_payload_manifest`, `installer_ops_digest` | точный staging, манифест payload и отпечаток базовых записей операций |
| `status` | `done` (выкачено и опубликовано); `installer_unknown` (отправленное обновление без надёжного исхода — сверить записи и стек вручную, не повторять); `installer_update_failed` (отправленное обновление достоверно не удалось; автоматически не повторяется); `refused` (предусловия, ничего не начато); `blocked` (другой `release.sh` держит блокировку); `state_exists` (есть сохранённое состояние, запуск без `--continue`); `continue_refused` (`--continue` после начатого, но не чисто завершённого боевого прогона); `failed_before_cutover` (стоп до боевого прогона: тег, push, сборка, dist, образы compose-установки, stage, репетиция, отказ боевого прогона до записи; прод не тронут); `failed_before_flip` (боевой прогон упал до flip хаба, восстановление по `recovery`); `stop_and_report` (после flip хаба, блок в `stop_block`); `cutover_unknown` (нет полного файла результата cutover — читать его лог, не повторять); `stopped_before_publish` (cutover `done`, но мягкие ошибки или провал `check-proxy`); `publish_failed` (публикация могла пройти частично; `--continue` её повторит); `promote_failed` (выпуск опубликован, `latest` у образов не переведён; `--continue` повторит перевод); `interrupted` (TERM или INT самому release.sh: идущая дочерняя команда сначала доработает; на боевом прогоне и публикации остановка откладывается, пока не записан их исход); `error` (неожиданный выход release.sh); `reporting_failed` (код 4: не записались раздел журнала или состояние; `reason` начинается с исхода выпуска `release <статус>: …`, `published` верен) |
| `exit_code`, `reason`, `phase` | код выхода, причина одной строкой, фаза остановки |
| `continued`, `started_at`, `finished_at` | был ли `--continue`; время UTC |
| `path`, `path_reasons`, `rehearsal_skipped`, `vzdump_skipped` | выбранный путь (`fast`, `rehearsed`, `full`), все причины одной строкой, пропущены ли репетиция и vzdump |
| `rehearsal_retried`, `rehearsal_fail_codes` | был ли повтор репетиции; коды последней провалившейся |
| `cutover_status`, `soft_failures`, `soft_by_kind`, `speech_soft_failures`, `worker_downtime_s`, `hub_interruption_s`, `dump`, `vzdump_archive`, `stop_block` | из файла результата cutover (§11.4) |
| `proxy_check`, `published` | `pass`/`fail`/`not_run`; `yes`/`no` |
| `pending` | что осталось людям: `check-proxy --positive` (вход, оркестратор), чек-лист владельца, мягкие ошибки диктовки; при `STOP-AND-REPORT` — первым пунктом |
| `log`, `state`, `journal`, `rehearsal_result`, `rehearsal_log`, `cutover_result`, `cutover_log` | пути |

Состояние `release-X.Y.Z.state` — те же строки `ключ=значение`: `format`, `version`, `tag`, `sha` (закреплённый), `started_at`, `phase_<фаза>=<started|done|failed|withheld|refused_token|…> <время UTC>`, пути `log_<фаза>` и `rehearsal_result`/`cutover_result`, id и digest образов `image_<имя>_id`/`image_<имя>_digest`/`image_<имя>_mirror_digest`, счётчики `rehearsals`/`executes`, коды выхода процессов `rehearsal_exit`/`execute_exit`, `route_path`/`route_rehearsal`/`route_vzdump`/`route_reasons`/`route_forced` (путь выпуска), `execute_readgate_retries` (сколько раз повторяли доказанный отказ на воротах чтения), `last_status`.

Раздел журнала (заголовок `## Update to X.Y.Z (<sha>) by scripts/release.sh: <статус>, …`, sha в обратных кавычках) дописывается на каждом пути после старта (попытка, не дошедшая до старта, — короткой записью, см. «Попытки»): итог, фазы, путь выпуска (`Path:`), опубликованные образы с digest (`Images`), итог cutover (мягкие ошибки, простой, точки восстановления, блок STOP), пути всех логов, отклонения (пропущенные репетиция или vzdump, повтор репетиции, удержанная публикация) и «Left for the owner»: `EXPECTED_LOGIN=<логин> scripts/check-proxy.sh <origin> --positive` всегда «pending» — его запускает оркестратор (владельцу придёт push о входе), затем проверки со входом из чек-листа владельца в конце лога cutover. Заполненные руками строки (числа из логов, `removed` retention) по-прежнему добавляет оркестратор.

**При `STOP-AND-REPORT`** — как в шаге 6 ручного пути: ничего сверх напечатанного, блок из `stop_block` в журнал, позвать владельца. `release.sh` ничего не восстанавливает и не повторяет.

#### Раздельная подготовка: prebuild, validate, stage, activate

Раздельный путь — только для принятого хоста установщика (`installer.sh detect` = `installer`). Он готовит тот же однопроходный выпуск заранее и оставляет на владельца короткое переключение. Общий `release.lock` и файл `release-X.Y.Z.state` делят оба пути: состояние с `format=2 mode=split` никогда не продолжается через `ship`, а состояние `ship` не принимается раздельными командами. Все команды запускаются на `main` в основном чекауте, на точном проверенном SHA, с полной аттестацией гейта.

```bash
scripts/release.sh prebuild X.Y.Z [--continue]     # приватная подготовка, конец: awaiting_compose
scripts/release.sh validate X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
scripts/release.sh stage X.Y.Z --from-job UUID [--updater-job UUID] [--continue]
scripts/release.sh activate X.Y.Z [--continue]     # только по слову владельца
```

`prebuild` проверяет `main`, гейт, свободную версию, прежний опубликованный выпуск, read-only установщик и пин CLI, затем собирает настоящий dist без тега (`scripts/build-release.sh --candidate`), строит и сканирует те же образы, тянет прежние образы по digest, заранее собирает `spec_compat` и стабильный снимок хоста и пишет вход Compose (`scripts/compose-e2e/runner.sh input`). Вход, исходные id образов, прежние образы и полный перечень dist с EXPECT закрепляются отдельными файлами с SHA256 в `.superpowers/deploy/split-X.Y.Z/`. Ничего не тегируется, не пушится и не публикуется; итог — `awaiting_compose` и путь к входу без секретов.

Матрицу Compose оркестратор запускает через `job_run` (`runner.sh run`, `lease: "gate"`, точный `source`, `outputs: [".compose-out"]`; обычные случаи — на раннере, `updater_*` — на совместимом локальном Docker). Перед передачей UUID в `stage` оркестратор сам проверяет `job_status`: `succeeded`, код 0, нужная машина, сбор результатов и совпадение источника/аренды. Вход #79 хранит точные id образов без тегов и digest; digest и версия прежнего опубликованного выпуска закреплены рядом (`images.previous.json`, `previous_tag`/`previous_version` в состоянии), а отчёт обязан назвать те же id.

`validate` только читает job-outputs, вызывает `runner.sh verify` и закрепляет сводный отчёт; публичных действий нет. `stage` повторяет проверку, сверяет гейт, SHA, вход, прежний выпуск и фактические образы, повторяет стабильный снимок, пишет намерение тега, ставит подписанный тег, атомарно пушит `main` и тег, отправляет versioned-образы в оба реестра, проверяет digest и анонимное чтение, собирает `stage-assets` на приватной копии (исходный dist сверяется с закреплённым перечнем), закрепляет 12 файлов payload и передаёт их в staging хаба без перезаписи. Итог — `prepared`: тег и образы уже видны публично, установка не переключена, GitHub/Forgejo Release и `latest` не созданы, PBS не запускался.

`activate` не компилирует, не собирает образы и не запускает E2E. Он сверяет гейт, локальный и удалённый тег, `main`, вход, отчёт, dist, образы в обоих реестрах и staging. В окне (`installer.sh window --with-backup`) до резервного копирования и после проверки PBS заново проверяются хост, БД, записи операций хаба и воркера, занятость, вызывающий процесс и привязка исполнений. Закреплённый `spec_compat` проходит на текущем воркере и каждом различном бинарнике сопровождения. За время копирования исполнения могут завершиться или появиться. У сохранившихся id путь и хеш сопровождения обязаны остаться прежними.

Окончательный набор закрепляется после проверки PBS. Перед отправкой обновления хаба установщик ещё раз проверяет именно этот свежий архив и точное совпадение исполнений. Тот же набор требуется перед обновлением воркера и после него. Затем идут негативный `check-proxy`, публикация, `latest` и журнал. Итог — `done`. Время от входа `activate` до worker+proxy, до публикации и общее пишется в состояние, итог и журнал как измерение; превышение цели 300 с не превращается в успех и не останавливает уже применённый выпуск.

**Если состав снова изменился перед отправкой хабу**, проверьте итог попытки, `release-X.Y.Z.state` и журнал `log_hub-update`. Для нового окна нужен доказанный отказ: `phase_hub-update=refused` с отметкой времени, `hub_exit=2`, `hub_dispatched=no`, `hub_status=refused`, пустые `hub_record` и `hub_update_exit`, без следов отправки или следующих фаз. После устранения причины и по новому разрешению владельца выполните `scripts/release.sh activate X.Y.Z --continue` с теми же каталогами состояния, dist и гейта и теми же блокировками. Если сохранённый снимок PBS ещё свеж, проверяется он же. Новое окно пишется отдельно в `installer-X.Y.Z/window-N/`; его номер и хеши закрепляются вместе с началом операции хаба. Предыдущие доказательства сохраняются. Прерванная запись окна сама по себе не разрешает отправку.

Если выпуск подготовлен до исправления, оставьте основной чекаут на исходном проверенном SHA. Из его корня вызовите проверенный исправленный драйвер из отдельного каталога с полным деревом `scripts`, например `/srv/release-driver/scripts/release.sh activate X.Y.Z --continue --prepared-here`. Флаг относится только к этому способу продолжения: драйвер читает конфигурацию, гейт и состояние из исходного чекаута с теми же настройками путей. Первый отказ старого формата проверяется по исходным файлам окна.

Если отправка возможна, операция начата без подтверждённого исхода, доказательства неполны или расходятся, новое окно не открывается. Сверьте записи операций и фактическое состояние установки с владельцем. Не исправляйте хеши вручную, не удаляйте файлы и не останавливайте сессии ради повтора.

Неопределённый исход отправленного обновления (`installer_unknown`) не повторяется ни `activate`, ни `--continue`. Отказ до тега не делает ничего публичным; отказ после тега сообщает, что именно уже видно снаружи. Ошибка воркера после успешного хаба не выдаётся за «ничего не изменилось».

#### Ручной путь (запасной)

Если `release.sh` недоступен или нужно пройти шаги руками (например, после `stopped_before_publish`): тег и push (`git tag -s vX.Y.Z -m "Версия X.Y.Z"`, `git push --atomic origin main vX.Y.Z`), `scripts/build-release.sh vX.Y.Z --local`, затем шаги ниже, затем `scripts/check-proxy.sh <origin>` и `scripts/publish-release.sh vX.Y.Z`. Выполнять дословно, на машине воркера, из чекаута, где лежит toolkit. Подставить `SHA` (12 hex), `VER` (`X.Y.Z`), `SRC` (чекаут, из которого собран dist) и `DIST` (каталог с `dist/<SHA>`). Логи сохранять в `.superpowers/deploy/` основного чекаута.

`publish-release.sh` загружает только перечисленное в `assets.inventory` и без него отказывает: список составляет фаза `stage-assets` (или те же шаги руками — `build-images.sh`, `scan-layers.py`, `compose-e2e/run.sh`, `docker push` в `git.fenicu.com/fenicu`, `regctl image copy` тех же digest в `ghcr.io/fenicu`, дописать `digest` в `images.json`, `scripts/compose/release-assets.sh --dist "$DIST/$SHA" --images images.json --version "$VER"`; делать это до stage, потому что `SHA256SUMS` dist меняется). При повторном запуске уже опубликованные файлы скачиваются и сверяются по содержимому; расхождение — отказ, лишний файл из выпуска удаляют руками. Если выпуск опубликован руками (например, после `stopped_before_publish`), `latest` переводят тоже руками, для каждого из пяти образов: в `git.fenicu.com/fenicu` — `docker tag <id из состояния> git.fenicu.com/fenicu/canterlot-<имя>:latest && docker push git.fenicu.com/fenicu/canterlot-<имя>:latest` (`regctl` туда не пишет), в `ghcr.io/fenicu` — `regctl image copy ghcr.io/fenicu/canterlot-<имя>@<digest из состояния> ghcr.io/fenicu/canterlot-<имя>:latest`.

1. **Dist.** `cd "$DIST/$SHA" && sha256sum --quiet -c SHA256SUMS && cat RELEASE EXPECT` — все строки OK, `source=` начинается с `SHA`, `EXPECT` содержит `format=1`. В журнал: число файлов и строку `capabilities=`.
2. **Stage.** `scripts/deploy/stage.sh "$SHA" --source "$SRC" --dist "$DIST" 2>&1 | tee .superpowers/deploy/stage-$VER.log` — конец `staged <SHA> everywhere; current/build untouched`.
3. **Dry-run — необязательно**, в штатный порядок не входит: репетиция (шаг 4) выполняет все его проверки, включая `target-check`. Если нужен ручной осмотр: `scripts/deploy/cutover.sh "$SHA" --dry-run --source "$SRC" --dist "$DIST" 2>&1 | tee .superpowers/deploy/dryrun-$VER.log` — конец `dry-run PASS`; проверить в логе `target check PASS`, `preflight PASS`, `verify PASS`, строки `maintenance:` и `chunk merge preview:`. Любой `SOFT-FAIL`/`HARD-FAIL` — стоп, разобраться, повторить. Строки `SPEECH-SOFT` (диктовка) выкат не останавливают: записать в журнал и разобраться отдельно (§12.7).
4. **Репетиция.** `scripts/deploy/cutover.sh "$SHA" --rehearse --source "$SRC" --dist "$DIST" --result .superpowers/deploy/rehearsal-$VER.result 2>&1 | tee .superpowers/deploy/rehearsal-$VER.log` — конец `rehearsal PASS: … N writes printed as WOULD-WRITE, none executed`, в файле результата `status=pass`. Любой `SOFT-FAIL`/`HARD-FAIL`, в том числе в выводе `verify.sh` или `preflight.sh`, — провал без токена: стоп, разобраться, повторить; `SPEECH-SOFT` выкат не останавливает. Проверить: `target check PASS`, `preflight PASS`, строку `order: vzdump (everything runs) -> …` и порядок `WOULD-WRITE` (vzdump, стоп воркера, стоп хаба, pg_dump, flip и рестарт хаба, flip и старт воркера, затем PWA), строки `start-wait scenario` (пять штук и `real exec transitions`), `the control-worker scan finds exactly the live unit process`, `dump fully readable`, `verify PASS`; `current`/`build` на всех хостах не изменились.
5. **Боевой прогон** — в течение 2 часов после шага 4, без правок dist и toolkit между ними: скопировать строку `real run:` из конца лога и выполнить, добавив `--result .superpowers/deploy/cutover-$VER.result 2>&1 | tee .superpowers/deploy/cutover-$VER.log`. Если токен отвергнут (`expired` или `plan changed`, файл результата `status=refused`) — повторить шаг 4. Конец: `downtime: worker N s (stop -> state=live), hub N s (stop before the dump -> readyz ok)` (простой хаба считается от его стопа перед дампом, а не от рестарта) и `cutover done: hub=SHA, worker=SHA, web=SHA, down N s (worker stop -> live), hub interruption N s, soft failures 0, speech: … (speech soft issues N)`; в файле результата `status=done`. С первой остановки (стоп воркера) прогон игнорирует SIGPIPE и пишет каждую строку лога ещё и напрямую в `<результат без .result>.recovery.log`: если `tee` или терминал пропали, прогон и его восстановление идут дальше, а итог, блок STOP и файл результата остаются на диске.
6. **Если `STOP-AND-REPORT`** (`status=stop_and_report`, блок лежит в файле `stop_block`) — ничего не делать сверх напечатанного: вставить блок отчёта в журнал и позвать владельца. Если в блоке стоит «forward-only» (новый воркер уже жив), обычный шаг в нём один — возврат PWA; откат хаба или базы — только решением владельца после разбора (§11.4, «Блок STOP строится по фактам»). При `status=failed_before_flip` база не тронута и flip хаба не было. Если хаб уже остановили под дамп, скрипт сам поднимает его на прежнем релизе (сверив ссылку под замком хоста), затем воркер; не остановили — воркер восстановлен на прежнем релизе или вовсе не останавливался (`recovery=`). `recovery=needs_owner` — позвать владельца: хаб может стоять, и тогда в блоке `STOP BEFORE THE HUB FLIP` есть команда его старта, которая сама сверяет ссылку (`test "$(readlink current)" = "releases/<прежний>" && systemctl start …` под замком). Если воркер уже проверен живым на новом релизе, он, хаб и PWA остаются работать: остановка воркера заглушила бы доклады, которые идут с этой же машины, поэтому руками его не гасить. Ручные команды восстановления в отчёте берут те же host lock; откат базы — только `rollback-db.sh`.
7. **Журнал выката.** В `.superpowers/deploy/pilot-deploy-log.md` вставить шаблон раздела из конца лога cutover и заполнить: релиз и тег, токен (время выдачи, хэш плана) и пути трёх логов, строки `vzdump done`, `dump fully readable`, `hub on …`, `worker process … from release`, `worker state="live" … down time`, `chunk merge:`, `maintenance:`, `capabilities present`/`harness catalog has`, `precompressed …`, `verify PASS` (оба чтения), `speech: …` из строки `cutover done` и все `SPEECH-SOFT`, список `removed` из retention, все `SOFT-FAIL` как Deviations.
8. **Приёмка прокси** — `EXPECTED_LOGIN=<логин владельца> scripts/check-proxy.sh https://hub.example.com --positive` (§4.3): без сеанса JSON `401` хаба и вычищенные поддельные заголовки, затем вход по одноразовой ссылке во временный jar, адрес клиента в списке сеансов, выход. Владельцу придёт push о входе с этой машины; ссылка нигде не печатается.
9. **Владельцу** — чек-лист `owner checklist: authenticated checks` из конца лога (вход в PWA паролем или ключом доступа и баннер обновления, `GET /api/v1/config`, живая сессия, новые функции релиза) в раздел «Left for the owner».

### 11.8. Первый релиз с собственным входом

До этого релиза хаб брал владельца из `Remote-User` прокси, а перед `hub.example.com` стоит временный `basic_auth` в Caddy (узел Authelia выключен). Порядок первого выката (ADR-0005, спека входа §12), строго по шагам:

1. **Обычный выкат по §11.7 с `basic_auth` на месте.** Пока он стоит, `https://hub.example.com/` отвечает `401`, а новый хаб пишет новые виды WARN: `config_key_deprecated` (устаревшие `user_header` и `logout_url` в `hub.toml`), `client_ip_missing` (Caddy ещё не передаёт адрес клиента) и, если временный Caddy передаёт `Remote-User`, `identity_header_forwarded`. До dry-run на хосте хаба: в боевой `/etc/canterlot/hub.toml` добавить
   ```toml
   [auth.geoip]
   path = "/var/lib/canterlot/geoip/dbip-city-lite.mmdb"
   ```
   и создать каталог базы, принадлежащий служебному пользователю хаба: `install -d -o canterlot -g canterlot -m 0755 /var/lib/canterlot/geoip`. Без этой строки путь по умолчанию — `data/geoip/…` от каталога конфигурации, то есть `/etc/canterlot/data/geoip/`, куда `canterlot` писать не может (`geoip_dir_error`). Работающий старый хаб читает `hub.toml` только при старте, поэтому правка ему не мешает; но перезапускать старый хаб с ней нельзя (`[auth]` ему неизвестна, конфиг `deny_unknown_fields`), а при откате ниже этого релиза секция снимается (§11.4, правило отката на релиз без собственного входа). Гейт 3 preflight сверяет `hub.toml` с новыми структурами и секцию пропускает. Проверка: `runuser -u canterlot -- /opt/canterlot/releases/<sha>/bin/canterlot-hub geoip path --config /etc/canterlot/hub.toml` печатает `/var/lib/canterlot/geoip/dbip-city-lite.mmdb`. Затем для dry-run, репетиции и боевого прогона этого релиза в той же оболочке:
   ```bash
   export SITE_CODES="hub.example.com:401 git.example.com:200"
   export VERIFY_WARN_KINDS_OK="config_key_deprecated sign_in_global_lock client_ip_missing identity_header_forwarded"
   ```
   Переменные в план не входят, токен от них не меняется. Шаг geoip скачивает базу мест входа (файла ещё нет); его `SOFT-FAIL` выкат не останавливает, повтор — та же команда руками (`runuser -u canterlot -- /opt/canterlot/current/bin/canterlot-hub geoip update --config /etc/canterlot/hub.toml` на хабе). `check-proxy.sh` на этом шаге не запускается: `basic_auth` ещё отвечает вместо хаба.
2. **Ссылка входа владельцу — только через Gotify.** На хосте хаба:
   ```bash
   ssh hub 'runuser -u canterlot -- /opt/canterlot/current/bin/canterlot-hub auth recovery-link --config /etc/canterlot/hub.toml --push'
   ```
   Ожидаемый вывод — `sent`; в доклад идёт только «ссылка отправлена в Gotify». Если команда отвечает ошибкой (`notify_not_configured`, недоступен Gotify и т. п.) — стоп: ссылку без `--push` выкат не выпускает. Оркестратору передаётся точная команда, которую владелец выполнит сам в своём ssh, и ссылка не появляется ни в одном транскрипте и журнале:
   ```bash
   ssh hub 'runuser -u canterlot -- /opt/canterlot/current/bin/canterlot-hub auth recovery-link --config /etc/canterlot/hub.toml'
   ```
3. **Ждать подтверждения владельца**, что он вошёл по ссылке (PWA пока за `basic_auth`: сначала пароль Caddy, затем страница входа) и задал пароль или ключ доступа. Без подтверждения Caddy не трогать.
4. **Caddy — одна просмотренная правка.** На хосте web сначала посмотреть глобальные опции Caddyfile (блок `{ … }` в начале файла и импортируемые из него файлы): есть ли `servers { trusted_proxies … }`. Если есть, это не мешает правке ниже (она берёт `{remote_host}`, а не `{client_ip}`), но в доклад идёт строка с найденным значением; `{client_ip}` в этой правке не использовать ни в каком случае (§4.2). Затем копия Caddyfile рядом с меткой времени (`cp -p Caddyfile Caddyfile.bak-<YYYYMMDDTHHMMSSZ>`), затем один diff, который показывается целиком до применения:
   - убрать блок `basic_auth` сайта `hub.example.com` (и копирование `Remote-User` в запрос к хабу, если оно есть);
   - оставить чистку `request_header -Remote-*` и `request_header -X-Forwarded-*`, оставить или добавить `request_header -X-Canterlot-Proxy` и `request_header -X-Canterlot-Client-Ip`;
   - рядом с существующим `header_up X-Canterlot-Proxy {file.…}` добавить `header_up X-Canterlot-Client-Ip {remote_host}` (§4.2).

   Затем `docker exec caddy caddy validate --config <Caddyfile в контейнере> --adapter caddyfile` и только при успехе `docker exec caddy caddy reload --config <Caddyfile в контейнере> --adapter caddyfile`. Ошибка проверки — вернуть копию, Caddy не перезагружать.
5. **Приёмка.** Сначала без сеанса, затем с входом (владельцу придёт push о входе):
   ```bash
   EXPECTED_LOGIN=<логин владельца> scripts/check-proxy.sh https://hub.example.com
   EXPECTED_LOGIN=<логин владельца> scripts/check-proxy.sh https://hub.example.com --positive
   ```
   Провал любой проверки — вернуть копию Caddyfile (reload) и доложить; хаб при этом не откатывается. После приёмки `SITE_CODES` и `VERIFY_WARN_KINDS_OK` из оболочки убираются (умолчания уже ждут `hub.example.com:200`), а `user_header` и `logout_url` стоит убрать из `hub.toml`, чтобы `config_key_deprecated` не повторялся при каждом рестарте.

## 12. Служба распознавания речи

Диктовка в поле ввода PWA распознаётся службой `canterlot-speech` на хосте хаба ([docs/design/dictation.md](../design/dictation.md)): хаб принимает звук от PWA и пересылает его службе по unix-сокету `/run/canterlot-speech/speech.sock`. Распознаётся GigaAM-Multilingual-v2 через ONNX Runtime, детектор речи — Silero VAD. Служба работает в отдельном юните: песочница хаба (`PrivateDevices=yes`, `MemoryDenyWriteExecute=yes`, `ProtectSystem=strict`, `SystemCallFilter=@system-service`) не пускает к устройствам NVIDIA и запрещает память с записью и исполнением, без которых не работает драйвер CUDA. Бинарь едет в релизе хаба (`bin/canterlot-speech`, собран без CUDA — в нём только Silero VAD на CPU) и запускается из `current`, поэтому выкат и откат перезапускают юнит сами (§11.4, шаг 7). Сам юнит, драйвер, библиотеки ONNX Runtime, CUDA и cuDNN, пакет модели и `speech.toml` ставятся один раз руками, по шагам ниже.

Заполнители: `hub-host` — SSH-алиас хоста хаба, `gpu-host` — SSH-алиас машины с V100, где экспортировали пакет модели и снимали замеры, `<CTID>` — номер контейнера хаба (`HUB_CTID` в `site.env`), `<VER>` — версия драйвера NVIDIA на гипервизоре. Настоящие значения живут в `.superpowers/site.env` и в репозиторий не попадают.

### 12.1. Гипервизор: устройства GPU и ресурсы контейнера

На гипервизоре Proxmox, вне окна бэкапа 03:30 и не во время выката. Контейнер перезапускается: хаб недоступен около минуты, воркер переподключается сам, живые сессии продолжаются в своих сопровождениях.

```bash
# 1. Копия конфигурации контейнера
cp -p /etc/pve/lxc/<CTID>.conf /var/tmp/lxc-<CTID>.conf.bak-$(date -u +%Y%m%dT%H%M%SZ)

# 2. Узлы устройств есть на гипервизоре (nvidia-uvm появляется после загрузки модуля uvm)
ls -l /dev/nvidia0 /dev/nvidiactl /dev/nvidia-uvm /dev/nvidia-uvm-tools /dev/nvidia-modeset

# 3. Проброс в контейнер; gid=44 — группа video внутри контейнера Debian
pct set <CTID> -dev0 /dev/nvidia0,gid=44 -dev1 /dev/nvidiactl,gid=44 -dev2 /dev/nvidia-uvm,gid=44 \
    -dev3 /dev/nvidia-uvm-tools,gid=44 -dev4 /dev/nvidia-modeset,gid=44

# 4. Ресурсы: хаб, PostgreSQL и служба речи (её предел MemoryMax=4352M)
pct set <CTID> -cores 4 -memory 6144

# 5. Перезапуск контейнера и проверка
pct reboot <CTID>
pct exec <CTID> -- ls -l /dev/nvidia0 /dev/nvidiactl /dev/nvidia-uvm /dev/nvidia-uvm-tools /dev/nvidia-modeset
```

Если индексы `dev0`–`dev4` уже заняты другими пробросами, берутся свободные. После перезапуска: `readyz` хаба отвечает `{"status":"ok"}`, воркер снова `live`.

### 12.2. Драйвер NVIDIA в контейнере (только пользовательская часть)

Модуль ядра один на гипервизор, поэтому в контейнер ставится только пользовательская часть драйвера **ровно той же версии**, что модуль на гипервизоре, из того же `.run` от NVIDIA с `--no-kernel-module`. Так же устроены остальные контейнеры с GPU на этом гипервизоре.

```bash
# на гипервизоре: версия модуля
nvidia-smi --query-gpu=driver_version --format=csv,noheader

# в контейнере
VER=<VER>
cd /var/tmp
curl -fLO "https://download.nvidia.com/XFree86/Linux-x86_64/${VER}/NVIDIA-Linux-x86_64-${VER}.run"
sha256sum "NVIDIA-Linux-x86_64-${VER}.run"   # равен sha256 того же файла, которым ставился гипервизор
sh "NVIDIA-Linux-x86_64-${VER}.run" --no-kernel-module --silent
nvidia-smi                                    # видна Tesla V100, версия драйвера равна <VER>
```

После обновления драйвера на гипервизоре пользовательская часть в контейнере обновляется той же командой с новой версией, иначе `nvidia-smi` и служба получают `Driver/library version mismatch`, а движок уходит в режим CPU.

### 12.3. Библиотеки ONNX Runtime 1.23.2, CUDA 12 и cuDNN 9

Служба не несёт эти библиотеки в выпуске: они ставятся на хост один раз и подключаются юнитом через `LD_LIBRARY_PATH`. Раскладка:

| Каталог | Что лежит |
| --- | --- |
| `/opt/onnxruntime-1.23.2/lib` | `libonnxruntime.so.1.23.2`, `libonnxruntime_providers_cuda.so`, `libonnxruntime_providers_shared.so` |
| `/opt/cuda-12/lib` | `libcudart.so.12`, `libcublas.so.12`, `libcublasLt.so.12`, `libcufft.so.11`, `libcurand.so.10` |
| `/opt/cudnn-9/lib` | `libcudnn.so.9` и его подбиблиотеки (`adv`, `cnn`, `engines_*`, `graph`, `heuristic`, `ops`) |

`libcuda.so.1` даёт драйвер из §12.2. Глобальный `ldconfig` не нужен: `LD_LIBRARY_PATH` задан в юните, а ручные команды ниже передают его сами.

Версии жёсткие: ONNX Runtime 1.23.2 собран под CUDA 12 и cuDNN 9; сборки 1.31 и новее идут под CUDA 13, а CUDA 13 не поддерживает Volta (sm_70), то есть V100. Библиотеки берутся из колёс PyPI, а не с GitHub: GPU-хост не достаёт GitHub, и прод использует тот же источник. Колёса NVIDIA — `nvidia-cublas-cu12` 12.9.1.4, `nvidia-cudnn-cu12` 9.10.2.21, `nvidia-cufft-cu12` 11.4.1.4, `nvidia-curand-cu12` 10.3.10.19, `nvidia-cuda-runtime-cu12` 12.9.79; ONNX Runtime — `onnxruntime-gpu` 1.23.2, колесо cp312.

Место: распакованные библиотеки занимают около 2,3 ГБ, два пакета модели — около 3 ГБ, колёса во временном каталоге — ещё около 1,9 ГБ. Перед началом `df -h /` должен показать не меньше 8 ГБ свободных.

```bash
# на hub-host
apt-get install -y python3-pip
work=$(mktemp -d) && cd "${work}"
python3 -m pip download --no-deps --only-binary=:all: --dest wheels \
    --implementation cp --python-version 3.12 --abi cp312 \
    onnxruntime-gpu==1.23.2 \
    nvidia-cuda-runtime-cu12==12.9.79 \
    nvidia-cublas-cu12==12.9.1.4 \
    nvidia-cufft-cu12==11.4.1.4 \
    nvidia-curand-cu12==10.3.10.19 \
    nvidia-cudnn-cu12==9.10.2.21
cat >wheels/SHA256SUMS <<'EOF'
4f2d1f720685d729b5258ec1b36dee1de381b8898189908c98cbeecdb2f2b5c2  onnxruntime_gpu-1.23.2-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl
25bba2dfb01d48a9b59ca474a1ac43c6ebf7011f1b0b8cc44f54eb6ac48a96c3  nvidia_cuda_runtime_cu12-12.9.79-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl
453611eb21a7c1f2c2156ed9f3a45b691deda0440ec550860290dc901af5b4c2  nvidia_cublas_cu12-12.9.1.4-py3-none-manylinux_2_27_x86_64.whl
c67884f2a7d276b4b80eb56a79322a95df592ae5e765cf1243693365ccab4e28  nvidia_cufft_cu12-11.4.1.4-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl
49b274db4780d421bd2ccd362e1415c13887c53c214f0d4b761752b8f9f6aa1e  nvidia_curand_cu12-10.3.10.19-py3-none-manylinux_2_27_x86_64.whl
949452be657fa16687d0930933f032835951ef0892b37d2d53824d1a84dc97a8  nvidia_cudnn_cu12-9.10.2.21-py3-none-manylinux_2_27_x86_64.whl
EOF
(cd wheels && sha256sum -c SHA256SUMS)      # каждая строка обязана напечатать OK

mkdir ort nv
python3 -m zipfile -e wheels/onnxruntime_gpu-1.23.2-*.whl ort
install -d -m 0755 /opt/onnxruntime-1.23.2/lib /opt/cuda-12/lib /opt/cudnn-9/lib
cp -a ort/onnxruntime/capi/libonnxruntime.so.1.23.2 \
    ort/onnxruntime/capi/libonnxruntime_providers_cuda.so \
    ort/onnxruntime/capi/libonnxruntime_providers_shared.so /opt/onnxruntime-1.23.2/lib/
for w in wheels/nvidia_cuda_runtime_cu12-*.whl wheels/nvidia_cublas_cu12-*.whl \
    wheels/nvidia_cufft_cu12-*.whl wheels/nvidia_curand_cu12-*.whl; do
    python3 -m zipfile -e "$w" nv
done
cp -a nv/nvidia/*/lib/*.so* /opt/cuda-12/lib/
python3 -m zipfile -e wheels/nvidia_cudnn_cu12-*.whl nv
cp -a nv/nvidia/cudnn/lib/*.so* /opt/cudnn-9/lib/
chown -R root:root /opt/onnxruntime-1.23.2 /opt/cuda-12 /opt/cudnn-9
chmod -R u=rwX,go=rX /opt/onnxruntime-1.23.2 /opt/cuda-12 /opt/cudnn-9
cd / && rm -rf "${work}"
```

Проверка: провайдер CUDA находит все библиотеки, ни одного `not found`.

```bash
LD_LIBRARY_PATH=/opt/cuda-12/lib:/opt/cudnn-9/lib \
    ldd /opt/onnxruntime-1.23.2/lib/libonnxruntime_providers_cuda.so | grep 'not found'
# пусто
```

### 12.4. Пользователь, модель, `speech.toml` и юнит

Служба работает от своего пользователя с основной группой `canterlot` (группа сокета, через неё к нему подключается хаб) и дополнительной `video` (устройства GPU):

```bash
useradd --system --gid canterlot --groups video --home-dir /var/lib/canterlot-speech \
    --shell /usr/sbin/nologin canterlot-speech
install -d -o canterlot-speech -g canterlot -m 0750 /var/lib/canterlot-speech /var/lib/canterlot-speech/models
runuser -u canterlot-speech -- nvidia-smi    # GPU виден от имени службы
```

Пакет модели `gigaam-ml2-s320` собирает `scripts/speech/export-gigaam.py` на `gpu-host`; состав пакета и поля манифеста — в [dictation.md §3.4](../design/dictation.md#34-пакет-модели). На хосте экспорта он лежит в `/srv/models/gigaam-ml2-s320`. Из него `uv`-скрипт собирает отдельный CPU-only int8-пакет для живого хвоста при явном CPU-режиме и запасном переходе `auto`. Оба каталога копируются целиком и сверяются с их `manifest.json`: служба проверяет sha256 каждого файла из `files` при запуске и отказывается стартовать при расхождении.

```bash
# на gpu-host, из корня чекаута: экспорт CPU-пакета (сама установка на хаб здесь не выполняется)
uv run --default-index https://pypi.org/simple scripts/speech/quantize-gigaam-cpu.py \
    --src /srv/models/gigaam-ml2-s320 \
    --work /var/tmp/gigaam-int8-work \
    --out /srv/models/gigaam-ml2-s320-int8-cpu

# на hub-host: места хватает (2,3 ГБ библиотек + два пакета модели примерно по 1,5 ГБ)
df -h /var/lib/canterlot-speech /opt

install -d -o canterlot-speech -g canterlot -m 0750 /var/lib/canterlot-speech/models
ssh gpu-host 'tar -C /srv/models -cf - gigaam-ml2-s320 gigaam-ml2-s320-int8-cpu' \
    | tar -C /var/lib/canterlot-speech/models -xf -
for model in gigaam-ml2-s320 gigaam-ml2-s320-int8-cpu; do
    chown -R canterlot-speech:canterlot "/var/lib/canterlot-speech/models/${model}"
    find "/var/lib/canterlot-speech/models/${model}" -type d -exec chmod 0750 {} +
    find "/var/lib/canterlot-speech/models/${model}" -type f -exec chmod 0640 {} +
done

for model in gigaam-ml2-s320 gigaam-ml2-s320-int8-cpu; do
    cd "/var/lib/canterlot-speech/models/${model}"
    sha256sum manifest.json       # fp32: asr.manifest_sha256; int8: asr.cpu_manifest_sha256
    jq -r '.files | to_entries[] | "\(.value)  \(.key)"' manifest.json | sha256sum -c -
    # каждый файл пакета: OK
done
```

Silero VAD v6.2 (F32) остаётся тем же, что был у Parakeet, — он распаковывается из `handy-computer/silero-vad-v6.2-gguf` и нужен новой службе без изменений. Если файла ещё нет:

```bash
cd /var/lib/canterlot-speech/models
curl -fL -o silero-vad-v6.2.gguf \
    "https://huggingface.co/handy-computer/silero-vad-v6.2-gguf/resolve/main/silero-vad-v6.2-F32.gguf"
sha256sum silero-vad-v6.2.gguf
# 0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6  silero-vad-v6.2.gguf (1241056 байт)
chown canterlot-speech:canterlot silero-vad-v6.2.gguf && chmod 0640 silero-vad-v6.2.gguf
```

`/etc/canterlot/speech.toml.gigaam` (`root:canterlot`, `0640`) — пример из [configuration.md](../configuration.md#служба-распознавания-речи-speechtoml); значения ниже подставляются из проверок выше. Живой `/etc/canterlot/speech.toml` здесь не трогается: замену ставит §12.5, а прежний файл Parakeet до перехода лежит в `/etc/canterlot/rollback/`.

```bash
( umask 027
  cat > /etc/canterlot/speech.toml.gigaam <<'EOF'
socket = "/run/canterlot-speech/speech.sock"
device = "auto"
threads = 8
idle_unload = "30m"
cache_dir = "/var/cache/canterlot-speech"

[asr]
model_dir = "/var/lib/canterlot-speech/models/gigaam-ml2-s320"
manifest_sha256 = "<sha256 manifest.json из sha256sum выше>"
cpu_model_dir = "/var/lib/canterlot-speech/models/gigaam-ml2-s320-int8-cpu"
cpu_manifest_sha256 = "<sha256 manifest.json int8-пакета из sha256sum выше>"
onnxruntime = "/opt/onnxruntime-1.23.2/lib/libonnxruntime.so.1.23.2"
language = "auto"

[vad]
path = "/var/lib/canterlot-speech/models/silero-vad-v6.2.gguf"
sha256 = "<sha256 VAD из sha256sum выше>"
EOF
)
chown root:canterlot /etc/canterlot/speech.toml.gigaam && chmod 0640 /etc/canterlot/speech.toml.gigaam
```

Юнит — файл [`docs/deploy/canterlot-speech.service`](canterlot-speech.service) из репозитория, без правок, ставится под отдельным именем: `User=canterlot-speech`, `Group=canterlot`, `SupplementaryGroups=video`; `Environment=LD_LIBRARY_PATH` на три каталога §12.3; `ExecStart` из `/opt/canterlot/current`; `RuntimeDirectory=canterlot-speech` с режимом `0750` и `RuntimeDirectoryPreserve=yes` (каталог с сокетом переживает перезапуск службы: в контейнер хаба смонтирован он, а не файл сокета), `UMask=0077` (каталог кэша и `graphs/` — 0700, сокет служба явно ставит `0660 canterlot-speech:canterlot` после bind); `CacheDirectory=canterlot-speech` (`/var/cache/canterlot-speech`, режим `0700`, хозяин службы, переживает перезапуски); `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`, `NoNewPrivileges=yes` (кроме сокета и кэша службе писать некуда, `ReadWritePaths` нет); та же песочница, что у хаба (§2.7), где она не мешает CUDA: `SyslogIdentifier`, пустые `CapabilityBoundingSet=` и `AmbientCapabilities=`, `ProtectKernel*`, `ProtectControlGroups`, `ProtectClock`, `ProtectHostname`, `RestrictNamespaces`, `RestrictRealtime`, `RestrictSUIDSGID`, `LockPersonality`, `RemoveIPC`, `SystemCallArchitectures=native` и `RestrictAddressFamilies=AF_UNIX` (сети у службы нет); `DevicePolicy=closed` и явные `DeviceAllow` для пяти устройств NVIDIA; без `MemoryDenyWriteExecute` (драйвер CUDA отображает память с записью и исполнением), без `PrivateDevices` и без `SystemCallFilter` (набор вызовов драйвера NVIDIA не проверен на живой карте); `MemoryMax=4352M`, `MemorySwapMax=0`, `LimitCORE=0`; `Restart=on-failure`, `RestartSec=5s`, `TimeoutStopSec=15s`, не больше пяти неудачных запусков за 5 минут. Предел памяти: пик RSS на GPU — 2,1 ГиБ, int8-пакет на трёх замеренных клипах дал 2,04–2,21 ГиБ, но без `cpu_model_dir` прежний fp32 CPU-путь держит веса пакета (1,5 ГБ), промежуточные тензоры и до 10 минут звука одной диктовки — пик 3,4 ГиБ. Поэтому 4352M не уменьшается: это пик fp32 CPU × 1,25, округлённый до 256 МиБ, и он остаётся внутри 6 ГиБ контейнера. Своп и дамп памяти выключены, чтобы звук и текст не попали на диск.

```bash
# на hub-host: каталог для замен, которые ещё не установлены
install -d -m 0750 /etc/canterlot/staged

# с машины воркера, из чекаута
scp docs/deploy/canterlot-speech.service hub-host:/etc/canterlot/staged/canterlot-speech.service

# на hub-host
chmod 0644 /etc/canterlot/staged/canterlot-speech.service
systemd-analyze verify /etc/canterlot/staged/canterlot-speech.service
```

`LimitCORE=0` хаба (§2.7) ставится в тот же заход, если его ещё нет. Таблица `[dictation]` в `hub.toml` (`enabled`, `socket`) добавляется только после выката хаба, который её знает: старый хаб с ней не стартует (`deny_unknown_fields`).

**Уже работающая служба после переноса в compose.** Строку `RuntimeDirectoryPreserve=yes` из юнита репозитория добавляют до первого перезапуска службы: без неё systemd пересоздаёт каталог сокета, а смонтированный в контейнер хаба каталог остаётся на удалённом inode, и диктовка молча перестаёт работать. На хосте хаба:

```bash
sudo install -m 0644 docs/deploy/canterlot-speech.service /etc/systemd/system/canterlot-speech.service
sudo systemctl daemon-reload
sudo systemctl restart canterlot-speech
```

После перезапуска проверяют, что хаб отвечает на диктовку, а не только что служба `active`.

### 12.5. Переход, откат и приёмка

Переход делается один раз, в окно без выката. Работающая служба Parakeet не трогается до шага 4: конфигурацию она читает только при старте, а новый юнит применится при следующем запуске. §12.4 готовит замены под именами `/etc/canterlot/speech.toml.gigaam` и `/etc/canterlot/staged/canterlot-speech.service`; живые `speech.toml` и юнит не меняются, пока не сделана резервная копия.

**Свежая установка.** Живых `speech.toml` и юнита нет: шаг 2 пропускается, шаг 3 ставит подготовленные `.gigaam`-файлы и включает юнит без запуска (`systemctl enable canterlot-speech`): бинарь придёт с релизом на шаге 4. Шаг 6 (набор отката Parakeet) не нужен.

**Переход с Parakeet.**

1. **Подготовить хост.** §12.3 (библиотеки), §12.4 (пользователь, пакет модели, `speech.toml.gigaam`, staged-юнит). Пакет Parakeet остаётся на месте: он входит в набор отката.
2. **Сохранить живое до любой записи.** Копии кладутся в отдельный каталог, который systemd не сканирует:
   ```bash
   install -d -m 0750 /etc/canterlot/rollback
   install -m 0640 -o root -g canterlot /etc/canterlot/speech.toml /etc/canterlot/rollback/speech.toml.parakeet
   install -m 0644 /etc/systemd/system/canterlot-speech.service /etc/canterlot/rollback/canterlot-speech.service.parakeet
   ```
3. **Поставить замену и проверить её.** Только теперь живые файлы перезаписываются подготовленными:
   ```bash
   install -m 0640 -o root -g canterlot /etc/canterlot/speech.toml.gigaam /etc/canterlot/speech.toml
   install -m 0644 /etc/canterlot/staged/canterlot-speech.service /etc/systemd/system/canterlot-speech.service
   systemctl daemon-reload          # без рестарта: Parakeet дочитывает свой конфиг при старте
   scripts/deploy/preflight.sh "$SHA" --source "$SRC" --dist "$DIST"
   ```
   Ворота 3 `preflight.sh` сверяют `speech.toml` со строгой структурой `Config` нового `crates/canterlot-speech/src/config.rs` (неизвестные ключи, 64-шестнадцатеричные sha256). Строка `SPEECH-SOFT` — стоп и разбор до выката: служба с таким файлом не стартует. Для свежей установки живых файлов нет: шаг 2 пропускается, шаг 3 сразу ставит `.gigaam` и включает юнит без запуска.
4. **Выпустить релиз.** `scripts/release.sh ship X.Y.Z`; cutover (`cutover.sh`) кладёт новый бинарь и перезапускает `canterlot-speech` (§11.4, шаг 7). Первый запуск движка собирает кэш графов в `/var/cache/canterlot-speech`: около 50 с вместо обычных 10,4 с; прогрев в PWA это скрывает.
5. **Приёмка на хосте, руками.** Диктовка в выкате мягкая, поэтому успешный `cutover done` её не доказывает.
   - Служба запущена, сокет и кэш доступны только своим:
     ```bash
     systemctl status canterlot-speech --no-pager    # active (running); в журнале speech_started
     ls -ld /run/canterlot-speech /run/canterlot-speech/speech.sock /var/cache/canterlot-speech
     # drwxr-x--- canterlot-speech canterlot /run/canterlot-speech
     # srw-rw---- canterlot-speech canterlot /run/canterlot-speech/speech.sock
     # drwx------ canterlot-speech canterlot /var/cache/canterlot-speech
     runuser -u canterlot -- /opt/canterlot/current/bin/canterlot-speech health --socket /run/canterlot-speech/speech.sock
     # {"ok":true,"engine":"cold","mode":null,"model":"gigaam-ml2-e2e-s320"}, код 0
     runuser -u nobody -- /opt/canterlot/current/bin/canterlot-speech health --socket /run/canterlot-speech/speech.sock
     # INFO kind="speech_unavailable" ... Permission denied, код 1
     ```
   - Прогреть движок: открыть поле ввода в PWA (фокус шлёт `warm`) или начать короткую диктовку. Затем `health` должен показать `engine: "warm"`, `mode: "gpu"`:
     ```bash
     runuser -u canterlot -- /opt/canterlot/current/bin/canterlot-speech health \
         --socket /run/canterlot-speech/speech.sock
     # {"ok":true,"engine":"warm","mode":"gpu","model":"gigaam-ml2-e2e-s320","busy":false}
     ```
     `mode: "cpu"` при свободной карте значит, что CUDA-провайдер не поднялся; причина — в журнале (`gpu_error`, строки `CUDA`).
   - Прогнать запись живым алгоритмом (путь к WAV — свой, 16 кГц моно; результат — в журнал выката):
     ```bash
     runuser -u canterlot-speech -- env LD_LIBRARY_PATH=/opt/onnxruntime-1.23.2/lib:/opt/cuda-12/lib:/opt/cudnn-9/lib \
         /opt/canterlot/current/bin/canterlot-speech probe --config /etc/canterlot/speech.toml \
         --wav /var/lib/canterlot-speech/acceptance/clip.wav --realtime --json
     ```
     В выводе: `load_ms`, `stream_available`, длительности шагов потока, задержка слова p50/p90, задержка `final`, пик RSS и VRAM. На CPU с настроенным int8-пакетом `stream_available` должно быть `true`, а обновления `tentative` — приходить; без `cpu_model_dir` прежний fp32 CPU-путь потока не имеет.
   - Снять пик VRAM во время диктовок 1, 5, 15, 20 и 30 с. Опрос раз в 100 мс:
     ```bash
     nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits   # базовая линия
     while true; do
         nvidia-smi --query-compute-apps=pid,process_name,used_memory --format=csv,noheader
         sleep 0.1
     done | tee /var/tmp/vram.log     # Ctrl-C после последней диктовки
     ```
     В контейнере LXC `nvidia-smi` показывает PID хоста, а не контейнера: процесс движка ищите по строке `canterlot-spee`/`engine`, а прирост считайте от базовой линии. Цель — не больше 3050 МиБ на процесс.
   - Холодная загрузка: пять раз с пустым кэшем (`systemctl stop canterlot-speech; rm -rf /var/cache/canterlot-speech/*; systemctl start canterlot-speech`) и пять раз с готовым. Каждая загрузка — строка `engine_loaded` с `cache=built|hit` и `load_ms`; цель после установки — около 50 с с пустым кэшем и около 10,4 с с готовым, что и принято владельцем. Юнит пускает не больше пяти запусков за 5 минут (`StartLimitBurst=5`), и шестой `systemctl start` подряд кончается `start-limit-hit`: между сериями ждите 5 минут или выполняйте `systemctl reset-failed canterlot-speech` перед запуском.
6. **Набор отката** хранится, пока владелец не подтвердит новую диктовку:
   - каталог предыдущего релиза с бинарём Parakeet (`/opt/canterlot/releases/<sha>/bin/canterlot-speech`);
   - `/etc/canterlot/rollback/speech.toml.parakeet`;
   - `/etc/canterlot/rollback/canterlot-speech.service.parakeet`;
   - файлы модели Parakeet в `/var/lib/canterlot-speech/models` (`parakeet-tdt-0.6b-v3-Q8_0.gguf` и `silero-vad-v6.2.gguf` — общий VAD не удалять).

   Откат выполняется в этом порядке; `<sha>` — sha предыдущего релиза из набора:
   ```bash
   install -m 0640 -o root -g canterlot /etc/canterlot/rollback/speech.toml.parakeet /etc/canterlot/speech.toml
   install -m 0644 /etc/canterlot/rollback/canterlot-speech.service.parakeet /etc/systemd/system/canterlot-speech.service
   sed -i 's#^ExecStart=.*#ExecStart=/opt/canterlot/releases/<sha>/bin/canterlot-speech serve --config /etc/canterlot/speech.toml#' \
       /etc/systemd/system/canterlot-speech.service
   systemctl daemon-reload && systemctl restart canterlot-speech
   ```
   Это существующий проверенный путь восстановления (§11.4, «Откат хаба ниже релиза с диктовкой»), обвязку выката он не меняет.

### 12.6. Выключение диктовки

- Служба: `systemctl disable --now canterlot-speech`. Хаб видит недоступный сокет (`speech_unavailable`, INFO) и отвечает PWA, что диктовка недоступна. Выкат выключенный юнит не включает и не перезапускает (`dictation switched off by hand`). Включить обратно: `systemctl enable --now canterlot-speech`.
- Хаб: `[dictation] enabled = false` в `hub.toml`; действует после рестарта хаба (конфиг читается при старте), поэтому для быстрого выключения удобнее остановить службу.

### 12.7. Память GPU, журналы, сбои

- **VRAM.** Движок — дочерний процесс службы: загружается на первую диктовку или `warm` (10,4 с с готовым кэшем графов, около 50 с на первую сборку кэша, около 20 с для прежнего fp32 CPU-пути и 15–18 с для int8 в замерах §8) и через `idle_unload` (30 минут без диктовок) завершается целиком, освобождая память карты для других контейнеров. Пока движок загружен, он держит около 2,2 ГиБ VRAM. Если память карты занята другим пользователем GPU, при `device = "auto"` движок загружается на CPU (`mode=cpu`). С настроенным `cpu_model_dir` запасной int8-пакет продолжает выдавать промежуточный текст; без него fp32-путь выдаёт только окончательный по паузам. Следующая диктовка после выгрузки снова пробует GPU.
- **Журнал**: `journalctl -u canterlot-speech`. Строки `kind=…` уровня INFO: `speech_started`, `engine_spawned`, `engine_loaded` (режим, время загрузки и его части, состояние кэша, VRAM), `engine_unloaded`, `engine_killed` (причина), `dictation_started`, `dictation_finished` (длительность, задержки, число шагов потока, режим, исход). WARN: `engine_load_failed`, `engine_failed`, `engine_exited`, `cache_write_failed` (кэш графов не пишется, диктовка работает) — сбои движка, следующая диктовка запускает его заново. Звук и распознанный текст в журнал не пишутся никогда.
- **Выкат и проверка**: `cutover.sh` перезапускает службу после старта воркера (§11.4, шаг 7), `verify.sh` спрашивает `health` и читает её журнал. Всё это мягко: строки `SPEECH-SOFT` и итог `speech: …` в строке `cutover done` выкат, токен и откат не останавливают, их разбирают отдельно. Типичные причины: юнит в `failed` после пяти неудачных запусков (sha256 модели не сходится с `speech.toml`, нет ONNX Runtime или его библиотек — `systemctl status` и журнал), `health` с `"ok":false` (последняя загрузка движка не удалась), `speech_unavailable` у `health` (служба не слушает или у пользователя нет доступа к сокету).
- **Откат**: правило §11.4 «Откат хаба ниже релиза с диктовкой» — `[dictation]` убирается из `hub.toml`, миграция `0091_dictation_terms` идёт по строке 2 (восстановление базы), юнит на релизе без бинаря останавливается и выключается (`rollback-db.sh` делает это сам). Набор отката и ручные шаги — §12.5.

## 13. Общая память: разовый импорт файлов памяти Claude

Выполняется один раз при выпуске 1.43, после выката и проверки заполнения доменов (число разговоров по `work` и `personal` и строки без домена). Старые каталоги `~/.claude/projects/*/memory` остаются нетронутыми как резервная копия. Файлы с секретами не импортируются никогда: пропуск виден в манифесте.

1. **План.** На машине воркера, от пользователя, которому принадлежит `~/.claude`:

   ```bash
   canterlot-worker memory import-plan --root ~/.claude/projects --out /tmp/memory-manifest.toml
   ```

   По умолчанию рабочим считается всё под `~/work`; другие корни задаются повторяемым `--work-root`. План только читает: ссылки не раскрываются, файл крупнее лимита не читается. Корень `--root`, ссылающийся на другой каталог (symlink), команда отвергает с ошибкой `root is a symbolic link`; каталоги источника и `memory`, которые являются ссылками, в план не попадают. В выводе число каталогов, файлов, пропусков и неоднозначных имён.
2. **Просмотр манифеста владельцем.** В каждом блоке `[[dir]]` проверить `domain` и `project` (имя каталога `-h-work-thing` читается как `/h/work/thing` и как `/h/work-thing`; при `ambiguous = true` выбор остаётся за владельцем) и при необходимости поставить `skip` на файл. Причины пропуска: `credential_name`, `looks_like_secret`, `too_large` (больше 8 КиБ), `index_file` (`MEMORY.md`), `not_text`, `empty_body`. Лимит 8 КиБ считается по телу записи без заголовка `---`. У пропущенного файла в манифесте только `path`, `size` и `skip`: `subject`, `kind` и `sha256` пусты, ни содержимого, ни значения секрета там нет. Убрать `skip` с `looks_like_secret`, `credential_name` и `index_file` нельзя: `import-bundle` такой файл не включит, а хаб при применении откажет записи с таким именем источника.
3. **Пакет.**

   ```bash
   canterlot-worker memory import-bundle --manifest /tmp/memory-manifest.toml --out /tmp/memory-bundle.json
   ```

   Команда перечитывает ровно перечисленные файлы без пропуска и отказывает, если хэш любого из них изменился с момента плана. Тогда план составляется заново. Если корень манифеста, каталог источника или `memory` стали ссылкой, команда отказывает с ошибкой `path component is a symbolic link`.
4. **Сухой прогон.** Пакет переносится в контейнер хаба (`/tmp/memory-bundle.json`), дальше от пользователя хаба:

   ```bash
   sudo -u canterlot canterlot-hub memory import --config /etc/canterlot/hub.toml --bundle /tmp/memory-bundle.json --dry-run
   ```

   Транзакция выполняется целиком и откатывается; печатается тот же отчёт, что у настоящего применения: `created`, `skipped_existing`, `renamed_collisions`, `refused_secrets`, `refused_names`, `kind_remapped`. Ненулевой `refused_secrets` значит, что детектор хаба отклонил запись, которую воркер пропустил; ненулевой `refused_names` значит, что в пакете есть запись с именем `MEMORY.md` или с именем учётных данных, а такой пакет воркер не собирает: в обоих случаях пакет надо пересобрать. Одновременные применения идут по очереди (общая блокировка импорта), запись дважды не создаётся.
5. **Применение.**

   ```bash
   sudo -u canterlot canterlot-hub memory import --config /etc/canterlot/hub.toml --bundle /tmp/memory-bundle.json
   ```

   Повтор безопасен: запись определяется парой «путь источника и sha256», вторая попытка ничего не создаёт. Повторяющиеся темы получают суффикс ` (2)`, ` (3)`. Время изменения файла становится временем записи. После применения удалить `/tmp/memory-manifest.toml` и `/tmp/memory-bundle.json` на обеих машинах: в пакете содержимое памяти.

Для запуска нужна оболочка в контейнере хаба: это право владельца.
