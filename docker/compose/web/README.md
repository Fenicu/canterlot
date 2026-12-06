# Образ web: Caddyfile и точка входа

Образ собирается из `caddy:2.11-alpine`: бинарник `canterlot`, PWA и этот каталог.
При сборке `canterlot aio-caddyfile` печатает три файла:

- `/etc/caddy/Caddyfile.off` — HTTP на `:80`, только для localhost-origin;
- `/etc/caddy/Caddyfile.acme` — автоматический HTTPS для домена из `CANTERLOT_ORIGIN`;
- `/etc/caddy/Caddyfile.internal` — `tls internal` для имени или адреса в локальной сети.

`entrypoint.sh` выбирает файл по `CANTERLOT_TLS` и передаёт Caddy адрес сайта, имя для
`default_sni` и источник WebSocket.

## Контракт окружения

| Переменная | Значение |
|---|---|
| `CANTERLOT_TLS` | `off` (по умолчанию), `acme` или `internal` |
| `CANTERLOT_ORIGIN` | origin PWA вида `scheme://host[:port]`, по умолчанию `http://localhost:8480` |
| `CANTERLOT_ACME_EMAIL` | необязательная почта ACME, читает сам Caddy |
| `CANTERLOT_SITE` | выставляет точка входа: хост без схемы и порта, строчными буквами |
| `CANTERLOT_SNI` | выставляет точка входа: имя для `default_sni`, у IPv6-адреса без скобок, иначе совпадает с `CANTERLOT_SITE` |
| `CANTERLOT_WS_ORIGIN` | выставляет точка входа: источник WebSocket для CSP со схемой и портом (`ws://localhost:8480`, `wss://host:8443`) |
| `CANTERLOT_INTERNAL_CA_FILE` | выставляет точка входа в режиме `internal`: `/data/caddy/pki/authorities/local/root.crt` в томе `caddy-data` |

В режиме `off` точка входа отказывает, если `CANTERLOT_ORIGIN` не `localhost` и не
`127.0.0.1`: защищённые cookie и WebAuthn на другом хосте требуют HTTPS.

Caddy раскрывает эти переменные до разбора файла, поэтому точка входа принимает только
простые значения и иначе не стартует: в origin нет пути (кроме завершающего слеша),
запроса, учётных данных, пробелов и кавычек, имя вне ASCII пишется в punycode; в режиме
`off` схема `http`, в `acme` и `internal` — `https`; почта в режиме `acme` состоит из
латинских букв, цифр и знаков `._%+-` вокруг одного `@`.

Прокси идёт только на `hub-upstream:8080` (адрес `upstream`-сети), присланные клиентом
заголовки `Remote-*`, `X-Forwarded-*` и `X-Canterlot-*` срезаются (остаётся только метка
CSRF `X-Canterlot-Client: 1`), секрет прокси добавляется из
`/run/secrets/proxy/secret`: том `proxy-secret` монтируется в `/run/secrets/proxy`. CSP приходит из выпуска, в нём пример
`wss://chat.example.com` заменяется на `{$CANTERLOT_WS_ORIGIN}` и раскрывается Caddy при
старте.

## Проверки

`test-entrypoint.sh` проверяет точку входа с подставным `caddy`. `test-caddy.sh`
запускает эталонные Caddyfile в настоящем Caddy (нужен docker; без него тест
пропускается) и проверяет запрос через прокси с тестовым секретом.

## compose.grpc.yaml

Необязательный override публикует gRPC второй машине. Единственное изменение — порт у
`hub`; без файла gRPC наружу не выходит. Шаблон — `docker/compose/templates/compose.grpc.yaml`,
его рендерит `scripts/compose/render.sh`:

```yaml
services:
  hub:
    ports:
      - "${CANTERLOT_GRPC_BIND:?compose.grpc.yaml needs CANTERLOT_GRPC_BIND (host:port)}:7443"
```

`CANTERLOT_GRPC_BIND` — адрес и порт на хосте; с файлом, но без переменной compose
отказывает. Рекламируемое имя `CANTERLOT_GRPC_PUBLIC` уходит в SAN сертификата хаба и в код
присоединения; оно может отличаться от bind-адреса.
