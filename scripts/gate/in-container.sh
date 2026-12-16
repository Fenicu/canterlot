#!/usr/bin/env bash
# Полный гейт Canterlot внутри контейнера canterlot-gate: тот же scripts/gate.sh, что
# идёт на VM (npm ci, check.sh --all --no-web, наборы выката, check-web.sh),
# со своей PostgreSQL на 127.0.0.1:55441.
#
#   scripts/gate/in-container.sh --src DIR --out DIR --sha SHA12
#   scripts/gate/in-container.sh --src DIR --out DIR --sha SHA12 \
#       --fast --base FULLBASE --head FULLHEAD
#
# Быстрый прогон (--fast, scripts/gate/runner-fast.sh) после того же общего
# приготовления контейнера гоняет scripts/check.sh --fast --base <base> и
# кладёт в DIR только check.log и result.txt с head/base/exit: без аттестации
# и без шагов полного гейта по отдельности.
#
# Только внутри контейнера гейта: скрипт отказывает без метки CANTERLOT_GATE_CONTAINER=1,
# которую ставят scripts/gate-remote.sh и scripts/gate/runner-gate.sh, и с непустым /tmp.
# После всех отказов предусловий, до первого Cargo, освежается время отслеживаемых
# файлов рабочей копии (refresh_tracked_mtimes): копия задачи создана до очереди
# аренды и может оказаться старше артефактов в общем тёплом target.
#
# Окружение готовит scripts/gate-remote.sh:
#   /src              рабочая копия на проверяемом коммите (сюда же пишется
#                     web/node_modules);
#   /src/target       кэш сборки Rust, смонтирован снаружи (стенд ищет бинарники
#                     в target/debug, поэтому target лежит внутри /src, а не в /cache);
#   /out              каталог результата: result.txt, state.tsv и логи шагов
#                     (npm-ci.log, check.log, deploy.log, web.log) из scripts/gate.sh,
#                     gate.log с его выводом;
#   /cache/cargo      CARGO_HOME;
#   /cache/npm        npm_config_cache;
#   /tmp              свой tmpfs этого прогона с exec (база, сокеты, временные каталоги
#                     тестов): пустой при старте, уходит вместе с контейнером.
#
# Формат result.txt и state.tsv — как у scripts/gate.sh: строка с кодами возврата и
# временами, затем сводка nextest и первые упавшие тесты.
set -euo pipefail

# Рабочая копия задачи создаётся до очереди аренды, а target общий на все задачи
# репозитория: свежесть Cargo считается только по времени файлов, поэтому копия
# со старым временем выглядит свежей рядом с артефактами предыдущей задачи, даже
# если содержимое другое (пропадают новые файлы миграций, правки в тех же путях).
# Обновление времени всех отслеживаемых файлов до первой сборки заставляет
# пересобрать локальные крейты, не трогая содержимое, режим и кэш зависимостей;
# каталоги тоже касаются — build.rs может смотреть каталог целиком. Ошибка или
# небезопасный путь — отказ: тихий пропуск оставил бы устаревший артефакт.
# Ссылку-лист касаются саму по себе (-h), а не по ней; жёсткие связи,
# отсутствующие файлы и пути под .git/target/каталогами результата отказывают.
# Меняется только время модификации (touch -m), время доступа не трогается;
# касания идут пакетами по 500 файлов, а не процессом на файл.
refresh_tracked_mtimes() {
    local dir=$1 root top rel full cur rest part parent base links saw_sentinel=0
    local -A dirs=()
    local -a rels=() pending=() link_pending=()
    root=$(realpath -e -- "$dir") \
        || { printf 'FATAL: каталог рабочей копии не разрешить: %s\n' "$dir" >&2; return 1; }
    [[ -d "$root" && ! -L "$root" ]] \
        || { printf 'FATAL: рабочая копия не каталог или ссылка: %s\n' "$root" >&2; return 1; }
    top=$(git -C "$root" rev-parse --show-toplevel 2>/dev/null) \
        || { printf 'FATAL: %s не корень рабочей копии git\n' "$root" >&2; return 1; }
    top=$(realpath -e -- "$top") \
        || { printf 'FATAL: корень рабочей копии git не разрешить: %s\n' "$top" >&2; return 1; }
    [[ "$top" == "$root" ]] \
        || { printf 'FATAL: %s не корень рабочей копии git (корень %s)\n' "$root" "$top" >&2; return 1; }
    # Код именно этого перечисления проверяется конечным маркером: после
    # успешного git дописывается ещё один NUL, то есть пустая запись (у путей
    # git пустых не бывает). Упавший git маркер не печатает, и частичный вывод
    # отбрасывается до касания файлов. Файлов и уборки здесь нет вовсе.
    while IFS= read -r -d '' rel; do
        if [[ -z "$rel" ]]; then
            saw_sentinel=1
        else
            rels+=("$rel")
        fi
    done < <({ git -C "$root" ls-files -z && printf '\0'; })
    ((saw_sentinel)) \
        || { printf 'FATAL: git ls-files в %s не завершился успешно\n' "$root" >&2; return 1; }
    ((${#rels[@]} > 0)) \
        || { printf 'FATAL: в %s нет отслеживаемых файлов\n' "$root" >&2; return 1; }
    dirs["$root"]=1
    for rel in "${rels[@]}"; do
        base=${rel##*/}
        [[ -n "$rel" && "$rel" != /* && "$base" != . && "$base" != .. ]] \
            || { printf 'FATAL: небезопасный отслеживаемый путь: %s\n' "$rel" >&2; return 1; }
        case "$rel" in
            .git | .git/* | target | target/* | .fast-out | .fast-out/* | .gate-out | .gate-out/*)
                printf 'FATAL: отслеживаемый путь под запретным каталогом: %s\n' "$rel" >&2
                return 1 ;;
        esac
        parent=${rel%/*}
        [[ "$parent" != "$rel" ]] || parent=""
        cur=$root
        rest=$parent
        while [[ -n "$rest" ]]; do
            part=${rest%%/*}
            [[ -n "$part" && "$part" != . && "$part" != .. ]] \
                || { printf 'FATAL: небезопасный отслеживаемый путь: %s\n' "$rel" >&2; return 1; }
            if [[ "$rest" == */* ]]; then rest=${rest#*/}; else rest=""; fi
            cur="$cur/$part"
            [[ -d "$cur" && ! -L "$cur" ]] \
                || { printf 'FATAL: каталог отслеживаемого пути отсутствует или ссылка: %s\n' "$cur" >&2; return 1; }
            dirs["$cur"]=1
        done
        full="$root/$rel"
        if [[ -L "$full" ]]; then
            # Сама ссылка, не цель: касания пакетом в конце, -h по ней не идёт.
            link_pending+=("$full")
        elif [[ -d "$full" ]]; then
            # Запись подмодуля: только каталог в общий список, внутрь чужого дерева не идём.
            dirs["$full"]=1
        elif [[ -f "$full" ]]; then
            links=$(stat -c %h -- "$full") \
                || { printf 'FATAL: не удалось проверить файл: %s\n' "$rel" >&2; return 1; }
            [[ "$links" == 1 ]] \
                || { printf 'FATAL: отслеживаемый файл имеет жёсткие связи, касание задело бы чужой путь: %s\n' "$rel" >&2; return 1; }
            pending+=("$full")
            if (( ${#pending[@]} >= 500 )); then
                touch -m -c -- "${pending[@]}" \
                    || { printf 'FATAL: не удалось обновить время файлов\n' >&2; return 1; }
                pending=()
            fi
        else
            printf 'FATAL: отслеживаемый путь отсутствует или не обычный файл: %s\n' "$rel" >&2
            return 1
        fi
    done
    if (( ${#pending[@]} > 0 )); then
        touch -m -c -- "${pending[@]}" \
            || { printf 'FATAL: не удалось обновить время файлов\n' >&2; return 1; }
    fi
    if (( ${#link_pending[@]} > 0 )); then
        touch -h -m -c -- "${link_pending[@]}" \
            || { printf 'FATAL: не удалось обновить время ссылок\n' >&2; return 1; }
    fi
    for cur in "${!dirs[@]}"; do
        [[ -d "$cur" && ! -L "$cur" ]] \
            || { printf 'FATAL: каталог рабочей копии изменился или ссылка: %s\n' "$cur" >&2; return 1; }
        touch -m -c -- "$cur" \
            || { printf 'FATAL: не удалось обновить время каталога: %s\n' "$cur" >&2; return 1; }
    done
}

# Локаль — C.UTF-8 из образа, как на VM. LC_ALL=C ломает тесты супервизоров:
# запуск двойников CLI в них уходит в таймаут (проверено: 20 падений вместо 2).

src=""
out=""
want_sha=""
stress_flag=()
fast=0
fast_base=""
fast_head=""
while (($#)); do
    case "$1" in
        --src) src=${2:?--src требует каталог}; shift ;;
        --out) out=${2:?--out требует каталог}; shift ;;
        --sha) want_sha=${2:?--sha требует sha12}; shift ;;
        --stress) stress_flag=(--stress) ;;
        --fast) fast=1 ;;
        --base) fast_base=${2:?--base требует полный sha}; shift ;;
        --head) fast_head=${2:?--head требует полный sha}; shift ;;
        *) echo "Использование: $0 --src DIR --out DIR --sha SHA12 [--stress] [--fast --base FULL --head FULL]" >&2; exit 2 ;;
    esac
    shift
done
[[ -n "$src" && -n "$out" && -n "$want_sha" ]] \
    || { echo "Использование: $0 --src DIR --out DIR --sha SHA12" >&2; exit 2; }
[[ "$want_sha" =~ ^[0-9a-f]{12}$ ]] || { echo "FATAL: --sha не sha12: $want_sha" >&2; exit 1; }
if ((fast)); then
    if [[ -z "$fast_base" || -z "$fast_head" ]] || (( ${#stress_flag[@]} )); then
        echo "Использование: $0 --fast требует --base FULL --head FULL без --stress" >&2
        exit 2
    fi
    [[ "$fast_base" =~ ^[0-9a-f]{40}$ ]] \
        || { echo "FATAL: --base не полный sha: $fast_base" >&2; exit 1; }
    [[ "$fast_head" =~ ^[0-9a-f]{40}$ ]] \
        || { echo "FATAL: --head не полный sha: $fast_head" >&2; exit 1; }
    [[ "${fast_head:0:12}" == "$want_sha" ]] \
        || { echo "FATAL: HEAD --head $fast_head не совпадает с --sha $want_sha" >&2; exit 1; }
elif [[ -n "$fast_base" || -n "$fast_head" ]]; then
    echo "Использование: --base и --head работают только вместе с --fast" >&2
    exit 2
fi
[[ -d "$src" ]] || { echo "FATAL: нет каталога исходников $src" >&2; exit 1; }
[[ -d "$out" ]] || { echo "FATAL: нет каталога вывода $out" >&2; exit 1; }
[[ -z "$(ls -A "$out")" ]] || { echo "FATAL: каталог вывода $out не пуст" >&2; exit 1; }
# Гейт кладёт в /tmp базу и сокеты и считает его своим. Метку ставят только
# scripts/gate-remote.sh и scripts/gate/runner-gate.sh через docker run -e; запуск руками по
# строке использования её не несёт и останавливается здесь.
[[ "${CANTERLOT_GATE_CONTAINER:-}" == 1 ]] || {
    echo "FATAL: скрипт запущен не в контейнере гейта (нет CANTERLOT_GATE_CONTAINER=1). Запускайте через scripts/gate-remote.sh или scripts/gate/runner-gate.sh" >&2
    exit 1
}
# Дерево с чужим HEAD гейт бы не заметил, поэтому sha проверяется до любой записи.
[[ "$(git -C "$src" rev-parse --short=12 HEAD)" == "$want_sha" ]] \
    || { echo "FATAL: HEAD в $src не $want_sha" >&2; exit 1; }
# Быстрый прогон сверяет полные SHA и чистоту до базы и шагов: рабочая копия
# задачи обязана быть ровно head с предком base и непустым diff между ними.
if ((fast)); then
    full_head=$(git -C "$src" rev-parse HEAD) \
        || { echo "FATAL: HEAD в $src не читается" >&2; exit 1; }
    [[ "$full_head" == "$fast_head" ]] \
        || { echo "FATAL: HEAD в $src $full_head не равен --head $fast_head" >&2; exit 1; }
    git -C "$src" merge-base --is-ancestor "$fast_base" "$fast_head" \
        || { echo "FATAL: base $fast_base не предок HEAD $fast_head" >&2; exit 1; }
    [[ "$fast_base" != "$fast_head" ]] \
        || { echo "FATAL: пустой diff: base равен head" >&2; exit 1; }
    [[ -n "$(git -C "$src" diff --name-only "$fast_base" "$fast_head")" ]] \
        || { echo "FATAL: пустой diff между base и head" >&2; exit 1; }
    # Код git status проверяется явно: пустой вывод упавшей команды — не чистота.
    status_out=$(git -C "$src" status --porcelain --untracked-files=all) \
        || { echo "FATAL: git status в $src не отработал: чистоту не доказать" >&2; exit 1; }
    [[ -z "$status_out" ]] \
        || { echo "FATAL: рабочая копия $src грязная" >&2; exit 1; }
    # Третий слой отказа Docker-diff (были fast-job и раннер): в контейнере
    # проверки образов без демона молча пропускаются, засчитывать нечего.
    docker_rc=0
    # shellcheck disable=SC1091 # путь к changed.sh задаётся рабочей копией в $src
    (cd "$src" && source scripts/deploy/changed.sh && fast_docker_changed "$fast_base") || docker_rc=$?
    [[ "$docker_rc" != 2 ]] \
        || { echo "FATAL: не удалось вычислить diff для проверок Docker в $src" >&2; exit 1; }
    if ((docker_rc == 0)); then
        echo "FATAL: diff затрагивает проверки образов, которым нужен настоящий Docker: выполните локально быструю проверку (check.sh --fast) с базой $fast_base на машине с Docker" >&2
        exit 1
    fi
fi
# /tmp — свой tmpfs этого прогона: его монтируют gate-remote.sh и runner-gate.sh, и он
# уходит вместе с контейнером. Скрипт его не чистит (прежняя чистка на общем /tmp снесла
# бы файлы выката и сессий машины), а непустой /tmp — значит, контейнер получил чужой
# каталог: отказ.
[[ -z "$(ls -A /tmp)" ]] \
    || { echo "FATAL: /tmp не пуст: контейнеру гейта нужен свой пустой /tmp (его монтируют gate-remote.sh и runner-gate.sh)" >&2; exit 1; }

port=${CANTERLOT_TEST_PG_PORT:-55441}
export CANTERLOT_TEST_PG_PORT="$port"
export CARGO_HOME=${CARGO_HOME:-/usr/local/cargo}
# Кэш инструментов проверок — версионированный каталог внутри CARGO_HOME:
# HOME контейнера эфемерен, и бинарник из него терялся на каждом прогоне,
# а загрузка hadolint могла оборваться посередине. При смонтированном
# /cache/cargo (runner-gate.sh и runner-fast.sh) каталог лежит на нём и
# переживает прогоны; явное CANTERLOT_TOOLS_CACHE не трогаем, а при
# произвольном CARGO_HOME поведение остаётся прежним.
export_gate_tools_cache() {
    if [[ -z "${CANTERLOT_TOOLS_CACHE:-}" && "${CARGO_HOME:-}" == /cache/cargo ]]; then
        export CANTERLOT_TOOLS_CACHE=/cache/cargo/canterlot-tools
    fi
}
export_gate_tools_cache
export npm_config_cache=${npm_config_cache:-$HOME/.npm}

# Короткий TMPDIR: путь сокета исполнения — <runtime>/canterlot/<uuid>.sock, а
# canterlot-worker::supervisor::ipc отвергает путь длиннее 107 байт. Ровно /tmp,
# а не подкаталог: tests/it/exec.rs создаёт runtime через tempdir_in("/tmp"), а
# уборка в maintenance пускает её только внутри std::env::temp_dir().
export TMPDIR=/tmp
# scripts/gate.sh сам выбрал бы каталог в /dev/shm, а в контейнере это --shm-size=2g:
# TMPDIR гейта здесь задаётся явно и остаётся /tmp.
export CANTERLOT_GATE_TMPDIR=/tmp

# uid приходит снаружи (--user), записи о нём в /etc/passwd контейнера нет.
# libnss-wrapper подставляет запись из файла: она нужна не только initdb и postgres,
# но и тестам носителя — sshd ищет пользователя по имени из `id -un`, а без записи
# остаётся числовой uid, и sshd отвечает «Invalid user». Env держится до конца гейта.
if [[ -z "$(getent passwd "$(id -u)" || true)" ]]; then
    identity=$TMPDIR/identity
    mkdir -p "$identity"
    printf 'gate:x:%s:%s:Canterlot gate:%s:/bin/sh\nroot:x:0:0:root:/root:/bin/sh\n' \
        "$(id -u)" "$(id -g)" "$HOME" >"$identity/passwd"
    printf 'gate:x:%s:\nroot:x:0:\n' "$(id -g)" >"$identity/group"
    export NSS_WRAPPER_PASSWD="$identity/passwd"
    export NSS_WRAPPER_GROUP="$identity/group"
    export LD_PRELOAD=libnss_wrapper.so
fi

started=$SECONDS
phase() { printf '\n==> %s\n' "$1"; phase_started=$SECONDS; }
phase_done() { printf '    %s: %ds\n' "$1" $((SECONDS - phase_started)); }
die() { printf 'FATAL: %s\n' "$*" >&2; exit 1; }

# Все отказы предусловий выше уже пройдены (метка контейнера, HEAD, чистота
# быстрого пути, пустой /tmp), а Cargo ещё не вызывался: время отслеживаемых
# файлов освежается ровно здесь, до любой сборки на тёплом target. Вне
# контейнерных маршрутов (метка ставится только вызывающими скриптами) скрипт
# отказывает раньше и чужую рабочую копию не трогает.
refresh_tracked_mtimes "$src" \
    || die 'не удалось обновить время отслеживаемых файлов рабочей копии'

sha=$want_sha
printf 'гейт %s: src=%s out=%s, pg=127.0.0.1:%s\n' "$sha" "$src" "$out" "$port"
printf 'cargo: %s, node: %s, psql: %s\n' "$(cargo --version)" "$(node --version)" "$(psql --version)"

# --- тестовая PostgreSQL ---
# scripts/test-db.sh поднимает docker-контейнер и на VM, и в гейте.
# Внутри контейнера docker нет:
# база уже поднята здесь же, поэтому подменяем docker заглушкой, которая отвечает
# «контейнер есть» и проверяет готовность локального pg_isready.
phase "тестовая PostgreSQL"
pgbin=""
for candidate in /usr/lib/postgresql/*/bin; do
    [[ -x "$candidate/initdb" ]] && pgbin=$candidate
done
[[ -n "$pgbin" ]] || die "нет initdb в /usr/lib/postgresql/*/bin"
pgdata=/tmp/canterlot-gate-pg
# Бюджет соединений как у scripts/test-db.sh: пул теста (5), соединение шаблона (1),
# отдельные пулы внутри тестов; 20 на поток с запасом, не меньше 500.
max_connections=$(($(nproc) * 20))
((max_connections < 500)) && max_connections=500
# Запись для uid уже подставлена выше, поэтому initdb и postgres видят своего
# пользователя; окружение общее для всего гейта, включая тесты носителя с sshd.
(
    rm -rf "$pgdata"
    # Локаль как у postgres:18.6-trixie из scripts/test-db.sh: от неё зависит
    # порядок кириллицы в тестах пресетов (en_US, а не байтовый C).
    "$pgbin/initdb" -D "$pgdata" -U canterlot --auth=trust --no-sync -E UTF8 \
        --locale=en_US.UTF-8 --lc-collate=en_US.UTF-8 --lc-ctype=en_US.UTF-8 \
        >/tmp/initdb.log 2>&1 \
        || { tail -n 40 /tmp/initdb.log >&2; die "initdb не удался"; }
    {
        printf "listen_addresses = '127.0.0.1'\n"
        printf 'port = %s\n' "$port"
        # Как в scripts/test-db.sh, плюс отключённые fsync: данные лежат в /tmp
        # контейнера, терять их не жалко.
        printf 'max_connections = %s\n' "$max_connections"
        printf 'fsync = off\n'
        printf 'synchronous_commit = off\n'
        printf 'full_page_writes = off\n'
        printf "unix_socket_directories = '/tmp'\n"
    } >>"$pgdata/postgresql.conf"
    "$pgbin/pg_ctl" -D "$pgdata" -l /tmp/postgres.log -w -t 60 start >/tmp/pgctl.log 2>&1 \
        || { tail -n 40 /tmp/postgres.log >&2; die "PostgreSQL не запустилась"; }
    "$pgbin/createdb" -h 127.0.0.1 -p "$port" -U canterlot canterlot \
        || die "не удалось создать базу canterlot"
    "$pgbin/psql" -h 127.0.0.1 -p "$port" -U canterlot -d canterlot -q \
        -c "ALTER ROLE canterlot PASSWORD 'canterlot'" >/dev/null
)

shim=/tmp/gate-bin
mkdir -p "$shim"
cat >"$shim/docker" <<EOF
#!/bin/sh
# Заглушка docker для scripts/test-db.sh: база уже поднята в этом контейнере.
case "\$1" in
    container|start|stop|rm|inspect) exit 0 ;;
    exec) exec pg_isready -h 127.0.0.1 -p $port -U canterlot -d canterlot ;;
    *) echo "docker-заглушка гейта: неизвестная команда: \$*" >&2; exit 1 ;;
esac
EOF
chmod 0755 "$shim/docker"
export PATH="$shim:$PATH"
pg_isready -h 127.0.0.1 -p "$port" -U canterlot -d canterlot >/dev/null || die "pg_isready не видит базу"
phase_done "PostgreSQL"

# --- быстрый прогон: scripts/check.sh --fast ---
# Тот же селектор diff, что у локального разработчика, — не копия: контейнер
# гоняет настоящий scripts/check.sh с --base ровно базой задачи. Результат
# пишется при любом коде: head/base/exit в result.txt и полный check.log.
if ((fast)); then
    phase "scripts/check.sh --fast"
    g=0
    (cd "$src" && CANTERLOT_NO_LEASE=1 bash scripts/check.sh --fast --base "$fast_base") >"$out/check.log" 2>&1 || g=$?
    phase_done "scripts/check.sh --fast"
    {
        printf 'head=%s\n' "$fast_head"
        printf 'base=%s\n' "$fast_base"
        printf 'exit=%s\n' "$g"
        printf 'duration_s=%s\n' $((SECONDS - started))
    } >"$out/result.txt"
    # Хвост печатает только раннер: он видит и незавершённый прогон.
    printf '\nfast %s base %s за %ds, код %s\n' "${fast_head:0:12}" "${fast_base:0:12}" $((SECONDS - started)) "$g"
    exit "$g"
fi

# --- сам гейт: scripts/gate.sh ---
# Шаги не перечисляются здесь заново: контейнер гоняет тот же scripts/gate.sh, что и VM
# (npm ci, check.sh --all --no-web, наборы scripts/deploy/tests/run.sh, check-web.sh),
# без аттестации и без аренды (воркера в контейнере нет). Покрытие проверяет
# scripts/gate-coverage.sh. HEAD рабочей копии сверен с --sha в начале, до чистки /tmp.
phase "scripts/gate.sh --no-attest"
g=0
(cd "$src" && CANTERLOT_NO_LEASE=1 bash scripts/gate.sh --no-attest "${stress_flag[@]}") >"$out/gate.log" 2>&1 || g=$?
phase_done "scripts/gate.sh"

# Состояние, сводка и логи шагов лежат в .superpowers/gate/<sha8> рабочей копии;
# выносим их в каталог результата, откуда их забирает scripts/gate-remote.sh (или носитель).
results="$src/.superpowers/gate/${sha:0:8}"
if [[ -d "$results" ]]; then
    cp -a "$results/." "$out/" || die "не удалось скопировать результаты из $results"
else
    printf 'FATAL: гейт не оставил %s\n' "$results" >&2
    g=1
fi
printf '\n'
[[ ! -f "$out/result.txt" ]] || cat "$out/result.txt"
printf '\nгейт %s за %ds, код scripts/gate.sh: %s\n' "${sha:0:8}" $((SECONDS - started)) "$g"

((g == 0)) || exit 1
