#!/usr/bin/env bash
# Самотест scripts/compose/render.sh: шаблоны рендерятся в обоих режимах, а
# `docker compose config` принимает итог для каждого сочетания override-файлов (база,
# +grpc, +sandbox, +updater, диктовка выключена) и показывает ожидаемые порты, сети и
# пользователей. Файл обновления отдельно: у него нет портов, сокет Docker только у него
# и только на чтение установка.
# Демон docker не нужен: `config` работает и у отдельного docker-compose. Без compose
# остаются только проверки текста, и тест говорит об этом.
#
#   bash scripts/compose/test-render.sh
set -euo pipefail
export LC_ALL=C

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
render="$repo/scripts/compose/render.sh"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/aio-test-render.XXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
fails=0
fail() {
    printf 'ПРОВАЛ: %s\n' "$*" >&2
    fails=$((fails + 1))
}

hex() { printf '%064d' "$1"; }
cat >"$tmp/images.json" <<EOF
{
  "hub": { "id": "sha256:$(hex 1)", "digest": "sha256:$(hex 11)" },
  "web": { "id": "sha256:$(hex 2)", "digest": "sha256:$(hex 12)" },
  "worker": { "id": "sha256:$(hex 3)", "digest": "sha256:$(hex 13)" },
  "speech": { "id": "sha256:$(hex 4)", "digest": "sha256:$(hex 14)" },
  "updater": { "id": "sha256:$(hex 5)", "digest": "sha256:$(hex 15)" }
}
EOF
jq 'del(.web.digest)' "$tmp/images.json" >"$tmp/no-digest.json"

# --- рендер ---
bash "$render" --images "$tmp/images.json" --out "$tmp/local" || fail 'локальный рендер упал'
bash "$render" --images "$tmp/images.json" --out "$tmp/release" --release --version 9.8.7 \
    || fail 'рендер выпуска упал'
if bash "$render" --images "$tmp/no-digest.json" --out "$tmp/bad" --release 2>"$tmp/err"; then
    fail 'рендер выпуска без digest не отказал'
fi
grep -q 'web' "$tmp/err" || fail 'отказ без digest не называет образ'
if bash "$render" --images "$tmp/images.json" --out "$tmp/local" 2>/dev/null; then
    fail 'рендер в непустой каталог не отказал'
fi

for dir in local release; do
    for file in compose.yaml compose.grpc.yaml compose.sandbox.yaml compose.updater.yaml env.example; do
        [[ -f "$tmp/$dir/$file" ]] || fail "$dir: нет $file"
    done
    if grep -n '@[A-Z_]*@' "$tmp/$dir"/compose*.yaml "$tmp/$dir/env.example"; then
        fail "$dir: остались подстановки"
    fi
done
grep -q "image: sha256:$(hex 1)\$" "$tmp/local/compose.yaml" || fail 'local: hub не по id'
grep -q "image: sha256:$(hex 5)\$" "$tmp/local/compose.updater.yaml" || fail 'local: updater не по id'
# Реестр выбирается переменной, digest один в обоих реестрах.
registry="\${CANTERLOT_REGISTRY:-ghcr.io/fenicu}"
grep -qF "image: $registry/canterlot-hub@sha256:$(hex 11)" "$tmp/release/compose.yaml" \
    || fail 'release: hub не по digest из выбираемого реестра'
grep -qF "image: $registry/canterlot-speech@sha256:$(hex 14)" "$tmp/release/compose.yaml" \
    || fail 'release: speech не по digest из выбираемого реестра'
grep -qF "image: $registry/canterlot-updater@sha256:$(hex 15)" "$tmp/release/compose.updater.yaml" \
    || fail 'release: updater не по digest из выбираемого реестра'
grep -qF "image: $registry/canterlot-speech-model:\${CANTERLOT_SPEECH_MODEL:-gigaam-ml2-int8}" "$tmp/release/compose.yaml" \
    || fail 'release: образ модели не из выбираемого реестра'
grep -qx '#CANTERLOT_REGISTRY=ghcr.io/fenicu' "$tmp/release/env.example" || fail 'env.example: нет CANTERLOT_REGISTRY'
if grep -q CANTERLOT_REGISTRY "$tmp/local/compose.yaml"; then
    fail 'local: образы по локальным id не должны зависеть от реестра'
fi
if grep -q "sha256:$(hex 1)" "$tmp/release/compose.yaml"; then
    fail 'release: остался локальный id'
fi
grep -q '9\.8\.7' "$tmp/release/compose.yaml" || fail 'release: версии нет в заголовке'
# Базы — только по digest.
model_tag="\${CANTERLOT_SPEECH_MODEL:-gigaam-ml2-int8}"
while read -r image; do
    case "$image" in
        *@sha256:[0-9a-f]*) ;;
        sha256:[0-9a-f]*) ;;
        *"$model_tag") ;;
        *) fail "образ не закреплён: $image" ;;
    esac
done < <(sed -n 's/^ *image: *//p' "$tmp/release/compose.yaml")

# Обновление заменяет compose.yaml, поэтому файл не предлагает раскомментировать в нём свои
# монтирования хоста, а отсылает к compose.override.yaml.
for dir in local release; do
    if grep -nE '^[[:space:]]*#[[:space:]]*-[[:space:]]+[~./$][^[:space:]]*:/' "$tmp/$dir/compose.yaml"; then
        fail "$dir: в compose.yaml закомментированные монтирования хоста"
    fi
    grep -q 'compose\.override\.yaml' "$tmp/$dir/compose.yaml" \
        && grep -q 'docs/deploy/compose\.md' "$tmp/$dir/compose.yaml" \
        || fail "$dir: compose.yaml не отсылает к compose.override.yaml и docs/deploy/compose.md"
done

# --- docker compose config ---
compose=()
if docker compose version >/dev/null 2>&1; then
    compose=(docker compose)
elif command -v docker-compose >/dev/null 2>&1; then
    compose=(docker-compose)
fi
if ((${#compose[@]} == 0)); then
    printf 'test-render: docker compose недоступен, проверки config пропущены\n' >&2
    if ((fails)); then exit 1; fi
    printf 'test-render: ok (без compose)\n'
    exit 0
fi

# Окружение пользователя не должно влиять на проверку.
while IFS= read -r name; do unset "$name"; done < <(env | sed -n 's/^\(CANTERLOT_[A-Z_]*\|COMPOSE_[A-Z_]*\)=.*/\1/p')

config() {
    local dir=$1
    shift
    (cd "$tmp/$dir" && "${compose[@]}" "$@" config --format json)
}

check_base() {
    local json=$1 label=$2
    jq -e '.name == "canterlot-aio"' "$json" >/dev/null || fail "$label: имя проекта"
    jq -e '[.services | keys[]] | sort == ["hub","init","postgres","secrets","speech","speech-model","web","worker","worker-init"]' \
        "$json" >/dev/null || fail "$label: набор сервисов"
    jq -e '.services.postgres.ports == null and .services.hub.ports == null' "$json" >/dev/null \
        || fail "$label: postgres или hub опубликован"
    jq -e '[.services.web.ports[] | "\(.host_ip):\(.published)->\(.target)"] | sort == ["127.0.0.1:8443->443","127.0.0.1:8480->80"]' \
        "$json" >/dev/null || fail "$label: порты web"
    jq -e '.services.web.networks.upstream.ipv4_address == "172.30.232.10"' "$json" >/dev/null \
        || fail "$label: адрес Caddy"
    jq -e '.networks.upstream.ipam.config[0].subnet == "172.30.232.0/24" and .networks.core.ipam.config[0].subnet == "172.30.233.0/24"' \
        "$json" >/dev/null || fail "$label: подсети"
    jq -e '.networks.db.internal and .networks.upstream.internal and .networks.core.internal and (.networks.egress.internal | not)' \
        "$json" >/dev/null || fail "$label: внутренние сети"
    jq -e '(.services.postgres.networks | keys) == ["db"]' "$json" >/dev/null || fail "$label: postgres вне db"
    jq -e '(.services.worker.networks | keys | sort) == ["core","egress"]' "$json" >/dev/null \
        || fail "$label: сети воркера"
    jq -e '(.services.web.networks | keys | sort) == ["egress","upstream"]' "$json" >/dev/null \
        || fail "$label: сети web"
    jq -e '.services.hub.networks.upstream.aliases | index("hub-upstream")' "$json" >/dev/null \
        || fail "$label: нет hub-upstream"
    jq -e '.services.hub.user == "980:980" and .services.worker.user == "1000:1000"' "$json" >/dev/null \
        || fail "$label: пользователи hub и worker"
    jq -e '[.services.secrets.user, .services.init.user, .services["worker-init"].user, .services["speech-model"].user] == ["0:0","0:0","0:0","0:0"]' \
        "$json" >/dev/null || fail "$label: root только у одноразовых"
    jq -e '.services.speech.user == "981" and .services.speech.group_add == ["980"] and .services.speech.healthcheck.test == ["CMD","canterlot-speech","health"] and .services.speech.healthcheck.start_period == "40s"' "$json" >/dev/null \
        || fail "$label: пользователь speech"
    jq -e '.services.worker.init == true and .services.worker.stop_grace_period == "1m0s"' "$json" >/dev/null \
        || fail "$label: init и stop_grace_period воркера"
    jq -e '.services.init.depends_on.postgres.condition == "service_healthy" and .services.hub.depends_on.init.condition == "service_completed_successfully" and .services.worker.depends_on["worker-init"].condition == "service_completed_successfully" and .services.speech.depends_on["speech-model"].condition == "service_completed_successfully"' \
        "$json" >/dev/null || fail "$label: порядок запуска"
    jq -e '[.services.hub.volumes[] | select(.target == "/etc/canterlot")][0].read_only == true' "$json" >/dev/null \
        || fail "$label: hub-etc у хаба не только на чтение"
    jq -e '[.services[] | .volumes[]? | select(.source == "pg-secret")] | length == 3' "$json" >/dev/null \
        || fail "$label: pg-secret у лишних сервисов"
    jq -e '[.services.init.volumes[] | select(.source == "pg-secret" or .source == "proxy-secret") | .read_only] == [true, true]' \
        "$json" >/dev/null || fail "$label: init без секретов только на чтение"
    jq -e '[.services.web.volumes[] | select(.source == "pg-secret")] | length == 0' "$json" >/dev/null \
        || fail "$label: Caddy видит пароль базы"
    jq -e '.services.worker.security_opt == null' "$json" >/dev/null || fail "$label: песочница ослаблена по умолчанию"
    # Метки hub — ровно переменные из hub.toml с теми же значениями, что получает init.
    jq -e --arg prefix "$hub_marker" '(.services.init.environment) as $init
        | (.services.hub.labels // {}) == ([["CANTERLOT_DICTATION", "CANTERLOT_GRPC_PUBLIC", "CANTERLOT_MODEL_BENCHMARKS_KEY_FILE", "CANTERLOT_ORIGIN", "CANTERLOT_OWNER_LOGIN", "CANTERLOT_RELEASE_BASE", "CANTERLOT_RELEASE_CHECK", "CANTERLOT_UPSTREAM_SUBNET"][] | {($prefix + .): $init[.]}] | add)' \
        "$json" >/dev/null || fail "$label: метки пересоздания hub не совпадают с окружением init"
    # То же для worker: init пишет из этих переменных worker.toml, а воркер читает его на старте.
    jq -e --arg prefix "$worker_marker" '(.services.init.environment) as $init
        | (.services.worker.labels // {}) == ([["CANTERLOT_OPENCODE_DEFAULT_MODEL", "CANTERLOT_OPENCODE_PROVIDERS", "CANTERLOT_OPENCODE_PROVIDER_MODELS"][] | {($prefix + .): $init[.]}] | add)' \
        "$json" >/dev/null || fail "$label: метки пересоздания worker не совпадают с окружением init"
    # serve не читает CANTERLOT_*: настройки приходят ему только из hub.toml.
    jq -e '.services.hub.environment == null' "$json" >/dev/null || fail "$label: окружение hub не пустое"
    # Docker не создаёт контейнер с пределом cpus больше числа процессоров хоста, поэтому
    # по умолчанию предела нет ни у одной службы.
    jq -e '[.services[] | select(.cpus != null)] == []' "$json" >/dev/null || fail "$label: предел cpus по умолчанию"
}
hub_marker=io.github.fenicu.canterlot.hub-toml.
worker_marker=io.github.fenicu.canterlot.worker-toml.

if config local >"$tmp/base.json"; then
    check_base "$tmp/base.json" base
    jq -e '.services.init.environment.CANTERLOT_UPSTREAM_SUBNET == "172.30.232.0/24" and .services.init.environment.CANTERLOT_DICTATION == "on" and .services.init.environment.CANTERLOT_RELEASE_CHECK == "on" and .services.init.environment.CANTERLOT_RELEASE_BASE == ""' \
        "$tmp/base.json" >/dev/null || fail 'base: окружение init'
else
    fail 'base: compose config упал'
fi

if config release >"$tmp/release.json"; then
    check_base "$tmp/release.json" release
else
    fail 'release: compose config упал'
fi
head -n1 "$tmp/release/compose.updater.yaml" | grep -q '^# canterlot 9\.8\.7:' \
    || fail 'release: в заголовке compose.updater.yaml нет версии'
head -n1 "$tmp/local/compose.updater.yaml" | grep -q '^# canterlot local build:' \
    || fail 'local: в заголовке compose.updater.yaml нет версии'

# Файл обновления: служба updater, своя сеть, сокет Docker, установка только на чтение и
# том с сокетом у хаба. Портов у updater нет, корень только для чтения.
if config local -f compose.yaml -f compose.updater.yaml >"$tmp/updater.json"; then
    jq -e '.services.updater.image == "sha256:0000000000000000000000000000000000000000000000000000000000000005"' \
        "$tmp/updater.json" >/dev/null || fail 'updater: образ не из локального id'
    jq -e '.services.updater.command == ["canterlot","updater","serve"]' "$tmp/updater.json" >/dev/null \
        || fail 'updater: команда'
    jq -e '.services.updater.user == "0:980" and .services.updater.read_only == true' "$tmp/updater.json" >/dev/null \
        || fail 'updater: пользователь или корень только для чтения'
    jq -e '.services.updater.cap_drop == ["ALL"] and .services.updater.ports == null' "$tmp/updater.json" >/dev/null \
        || fail 'updater: права или порты'
    jq -e '.services.updater.security_opt == ["no-new-privileges:true"]' "$tmp/updater.json" >/dev/null \
        || fail 'updater: no-new-privileges'
    jq -e '(.services.updater.networks | keys) == ["updater-egress"]' "$tmp/updater.json" >/dev/null \
        || fail 'updater: сеть'
    jq -e '.networks["updater-egress"].internal != true' "$tmp/updater.json" >/dev/null \
        || fail 'updater: сеть не выпускает наружу'
    jq -e '[.services.updater.volumes[] | select(.source == "/var/run/docker.sock" and .target == "/var/run/docker.sock")] | length == 1' \
        "$tmp/updater.json" >/dev/null || fail 'updater: нет сокета Docker'
    jq -e '[.services.updater.volumes[] | select(.target == "/install")][0].read_only == true' "$tmp/updater.json" >/dev/null \
        || fail 'updater: установка не только на чтение'
    jq -e '[.services.updater.volumes[] | select(.target == "/run/updater")][0].source == "updater-run"' "$tmp/updater.json" >/dev/null \
        || fail 'updater: том сокета не updater-run'
    jq -e '[.services.updater.volumes[] | select(.target == "/state")][0].source == "updater-state"' "$tmp/updater.json" >/dev/null \
        || fail 'updater: том состояния не updater-state'
    jq -e --arg home "$HOME" '.services.updater.environment.CANTERLOT_HOST_HOME == $home' "$tmp/updater.json" >/dev/null \
        || fail 'updater: CANTERLOT_HOST_HOME не из HOME'
    jq -e '.services.updater.environment.CANTERLOT_RELEASE_BASE == ""' "$tmp/updater.json" >/dev/null \
        || fail 'updater: CANTERLOT_RELEASE_BASE не пуст по умолчанию'
    jq -e '[.services.hub.volumes[] | select(.target == "/run/updater")][0].read_only == true' "$tmp/updater.json" >/dev/null \
        || fail 'updater: хаб не получает сокет только на чтение'
    jq -e '[.services | keys[]] | index("updater")' "$tmp/updater.json" >/dev/null \
        || fail 'updater: службы нет в объединённом файле'
else
    fail 'updater: compose config упал'
fi
if config local >"$tmp/no-updater.json" && jq -e '[.services | keys[]] | index("updater") | not' "$tmp/no-updater.json" >/dev/null; then
    :
else
    fail 'updater: служба появилась без compose.updater.yaml'
fi

# Оба реестра выпуска: по умолчанию GHCR, с CANTERLOT_REGISTRY — реестр проекта; digest тот же.
product_images() {
    jq -r '[.services | to_entries[] | select(.value.image | test("canterlot-")) | "\(.key)=\(.value.image)"] | sort | .[]' "$1"
}
expected_images() {
    local registry=$1 service name n
    for service in hub:hub:11 init:hub:11 secrets:hub:11 web:web:12 worker:worker:13 worker-init:worker:13 speech:speech:14; do
        IFS=: read -r service name n <<<"$service"
        printf '%s=%s/canterlot-%s@sha256:%s\n' "$service" "$registry" "$name" "$(hex "$n")"
    done
    printf 'speech-model=%s/canterlot-speech-model:gigaam-ml2-int8\n' "$registry"
}
for registry in '' git.fenicu.com/fenicu; do
    if CANTERLOT_REGISTRY=$registry config release >"$tmp/registry.json"; then
        diff <(product_images "$tmp/registry.json") <(expected_images "${registry:-ghcr.io/fenicu}" | LC_ALL=C sort) \
            || fail "release, CANTERLOT_REGISTRY='$registry': образы не те"
    else
        fail "release, CANTERLOT_REGISTRY='$registry': compose config упал"
    fi
done

if CANTERLOT_GRPC_BIND=127.0.0.1:17443 config local -f compose.yaml -f compose.grpc.yaml >"$tmp/grpc.json"; then
    jq -e '[.services.hub.ports[] | "\(.host_ip):\(.published)->\(.target)"] == ["127.0.0.1:17443->7443"]' \
        "$tmp/grpc.json" >/dev/null || fail '+grpc: порт хаба'
else
    fail '+grpc: compose config упал'
fi
if config local -f compose.yaml -f compose.grpc.yaml >/dev/null 2>&1; then
    fail '+grpc без CANTERLOT_GRPC_BIND не отказал'
fi

if config local -f compose.yaml -f compose.sandbox.yaml >"$tmp/sandbox.json"; then
    jq -e '.services.worker.security_opt | sort == ["apparmor=unconfined","seccomp=unconfined","systempaths=unconfined"]' \
        "$tmp/sandbox.json" >/dev/null || fail '+sandbox: security_opt'
else
    fail '+sandbox: compose config упал'
fi

if CANTERLOT_GRPC_BIND=0.0.0.0:7443 COMPOSE_FILE=compose.yaml:compose.grpc.yaml:compose.sandbox.yaml \
    config local >"$tmp/all.json"; then
    jq -e '.services.hub.ports and .services.worker.security_opt' "$tmp/all.json" >/dev/null \
        || fail 'COMPOSE_FILE: override не подхвачены'
else
    fail 'COMPOSE_FILE с обоими override упал'
fi

if CANTERLOT_DICTATION=off config local >"$tmp/off.json"; then
    jq -e '.services.init.environment.CANTERLOT_DICTATION == "off" and .services.speech.environment.CANTERLOT_DICTATION == "off"' \
        "$tmp/off.json" >/dev/null || fail 'диктовка off: окружение'
else
    fail 'диктовка off: compose config упал'
fi

# Смена любой переменной из hub.toml должна менять сервис hub: init перепишет файл, но
# работающий хаб compose пересоздаёт, только если изменилось его собственное описание.
for change in CANTERLOT_ORIGIN=https://chat.example.com CANTERLOT_OWNER_LOGIN=someone \
    CANTERLOT_GRPC_PUBLIC=hub.example.internal:7443 CANTERLOT_DICTATION=off CANTERLOT_UPSTREAM_NET=172.31.50; do
    if (export "${change?}" && config local >"$tmp/changed.json"); then
        jq -e --slurpfile base "$tmp/base.json" '.services.hub != $base[0].services.hub' "$tmp/changed.json" >/dev/null \
            || fail "${change%%=*}: сервис hub не изменился, up -d оставит старый хаб"
    else
        fail "$change: compose config упал"
    fi
done

# То же для worker.toml: без изменения сервиса worker он остался бы со старым каталогом.
for change in CANTERLOT_OPENCODE_PROVIDERS=anthropic,openrouter \
    'CANTERLOT_OPENCODE_PROVIDER_MODELS=openrouter=*:free' \
    CANTERLOT_OPENCODE_DEFAULT_MODEL=anthropic/some-model; do
    if (export "${change?}" && config local >"$tmp/changed.json"); then
        jq -e --slurpfile base "$tmp/base.json" '.services.worker != $base[0].services.worker' "$tmp/changed.json" >/dev/null \
            || fail "${change%%=*}: сервис worker не изменился, up -d оставит старый воркер"
        jq -e --arg name "${change%%=*}" --arg value "${change#*=}" '.services.init.environment[$name] == $value' \
            "$tmp/changed.json" >/dev/null || fail "${change%%=*}: init не получает значение"
    else
        fail "$change: compose config упал"
    fi
done

# Второй стек: другие имя, подсети, порты и uid.
if COMPOSE_PROJECT_NAME=second CANTERLOT_UPSTREAM_NET=172.31.50 CANTERLOT_CORE_SUBNET=172.31.51.0/24 \
    CANTERLOT_HTTP_BIND=127.0.0.1:9480 CANTERLOT_HTTPS_BIND=127.0.0.1:9443 CANTERLOT_UID=1001 CANTERLOT_GID=1002 \
    CANTERLOT_SPEECH_THREADS=8 config local >"$tmp/second.json"; then
    jq -e '.name == "second" and .services.web.networks.upstream.ipv4_address == "172.31.50.10" and .networks.upstream.ipam.config[0].subnet == "172.31.50.0/24" and .networks.core.ipam.config[0].subnet == "172.31.51.0/24" and .services.init.environment.CANTERLOT_UPSTREAM_SUBNET == "172.31.50.0/24" and .services.init.environment.CANTERLOT_CORE_SUBNET == "172.31.51.0/24"' \
        "$tmp/second.json" >/dev/null || fail 'второй стек: сети'
    jq -e '.services.worker.user == "1001:1002" and .services.init.environment.CANTERLOT_UID == "1001" and .services.speech.environment.CANTERLOT_SPEECH_THREADS == "8" and .services.speech.cpus == null' \
        "$tmp/second.json" >/dev/null || fail 'второй стек: uid или потоки'
    jq -e '[.services.web.ports[] | .published] | sort == ["9443","9480"]' "$tmp/second.json" >/dev/null \
        || fail 'второй стек: порты'
else
    fail 'второй стек: compose config упал'
fi

if ((fails)); then
    printf 'test-render: %d провалов\n' "$fails" >&2
    exit 1
fi
printf 'test-render: ok\n'
