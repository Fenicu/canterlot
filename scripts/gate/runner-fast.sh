#!/usr/bin/env bash
# Быстрый прогон ветки на раннере: scripts/check.sh --fast --base <base> в
# контейнере образа гейта, внутри рабочей копии, которую носитель подготовил
# для задачи (задачу ставит scripts/gate/fast-job.sh через job_run).
#
#   scripts/gate/runner-fast.sh <полный head> <полный base>
#
# Результат — только ./.fast-out (result.txt с обеими SHA и кодом, check.log):
# без аттестации полного гейта, без .gate-out и .ok. Кэши cargo/target/npm
# отдельные от полного гейта и общие только для быстрого прогона этого
# репозитория на этой машине (<корень>/cache-fast/<домен>/<репозиторий> на
# раннере, fast-cache рядом с задачами репозитория у носителя): задача
# сериализуется арендой gate из job_run, поэтому общий тёплый кэш безопасен.
# Код выхода — код scripts/check.sh --fast и сверки результата.
#   CANTERLOT_DOCKER        команда docker (по умолчанию docker; нужна тестам);
#   CANTERLOT_RUNNER_NAME   имя раннера для result.txt.
set -euo pipefail
export LC_ALL=C

die() { printf 'runner-fast: %s\n' "$*" >&2; exit 1; }
log() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }

if (($# != 2)); then
    echo 'Использование: scripts/gate/runner-fast.sh <полный head> <полный base>' >&2
    exit 2
fi
sha=$1
base=$2
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || die "аргумент head не полный sha: $sha"
[[ "$base" =~ ^[0-9a-f]{40}$ ]] || die "аргумент base не полный sha: $base"
sha12=${sha:0:12}

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
wt=$(pwd -P)
# Хвост ловушек сигналов — общий с cutover.sh и release.sh.
# shellcheck disable=SC1091 # путь к traps.sh задаётся рабочей копией
source "$wt/scripts/deploy/traps.sh"
# shellcheck disable=SC1091 # путь к changed.sh задаётся рабочей копией
source "$wt/scripts/deploy/changed.sh"
docker_cmd=${CANTERLOT_DOCKER:-docker}

head=$(git rev-parse --verify -q 'HEAD^{commit}') || die 'не git-копия'
[[ "$head" == "$sha" ]] || die "HEAD $head не совпадает с запрошенным head $sha"
[[ "$base" != "$sha" ]] || die 'пустой diff: base равен head'
git cat-file -e "${base}^{commit}" 2>/dev/null || die "base $base не объект коммита в этой копии"
git merge-base --is-ancestor "$base" "$head" \
    || die "base $base не предок HEAD $head"
changed=$(git diff --name-only "$base" "$head") || die 'git diff не работает'
[[ -n "$changed" ]] || die 'пустой diff: от base до head ничего не менялось'
status_out=$(git status --porcelain --untracked-files=all) \
    || die 'git status не работает: чистоту дерева не доказать'
[[ -z "$status_out" ]] || die 'рабочая копия грязная: быстрый прогон требует чистого HEAD'

# Проверки образов с настоящим Docker в контейнере молча пропускаются, поэтому
# такой diff раннер отклоняет до запуска с направлением на локальную проверку:
# зелёным такой пропуск не засчитывается. Ошибка вычисления diff — тоже отказ.
docker_rc=0
fast_docker_changed "$base" || docker_rc=$?
[[ "$docker_rc" != 2 ]] || die 'не удалось вычислить diff для проверок Docker: быстрый прогон не запускается'
if ((docker_rc == 0)); then
    die "diff затрагивает проверки образов, которым нужен настоящий Docker: выполните scripts/check.sh --fast --base $base локально на машине с Docker"
fi

# Расположение рабочей копии задачи одно из двух (см. carrier/stage.rs):
#   <корень>/jobs/<домен>/<задача>                    раннер, корень — с worker.toml;
#   <родитель>/.canterlot-jobs/<репозиторий>/<задача> носитель, рядом с основной копией.
# Имя задачи — UUID, у повтора с суффиксом попытки <uuid>-<n>=2.. (job_dir).
job_re='^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(-[0-9]+)?$'
name_re='^[A-Za-z0-9][A-Za-z0-9._-]*$'
job_name=$(basename "$wt")
[[ "$job_name" =~ $job_re ]] || die "имя каталога задачи не UUID с попыткой: $job_name"
# UUID занимает первые 36 символов; дальше — пусто (первая попытка) или -<n>=2..
job_uuid=${job_name:0:36}
job_suffix=${job_name:36}
[[ "$job_uuid" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] \
    || die "имя каталога задачи не UUID с попыткой: $job_name"
if [[ -n "$job_suffix" ]]; then
    if ! [[ "$job_suffix" =~ ^-([0-9]+)$ ]] || ((BASH_REMATCH[1] < 2)); then
        die "суффикс попытки в имени задачи неверен: $job_name"
    fi
fi
git_common=$(git rev-parse --path-format=absolute --git-common-dir) \
    || die 'не удалось найти общий каталог git'
git_common=$(realpath -e -- "$git_common") || die "общий каталог git не разрешить: $git_common"
[[ "$git_common" == /* && -d "$git_common" && ! -L "$git_common" ]] \
    || die "общий каталог git не найден: $git_common"
# Общий git не должен лежать внутри рабочей копии задачи или кэша: монтирование
# по своему пути и запись кэша обязаны идти мимо чужих деревьев.
[[ "$git_common" != "$wt" && "$git_common" != "$wt"/* ]] \
    || die "общий каталог git внутри рабочей копии задачи: $git_common"

parent_of_job=$(dirname "$wt")
grandparent=$(dirname "$parent_of_job")
layout=""
cache_root=""
layout_anchor=""
if [[ "$(basename "$grandparent")" == jobs ]]; then
    domain=$(basename "$parent_of_job")
    [[ "$domain" =~ $name_re ]] || die "неверный домен в пути задачи: $domain"
    layout_anchor=$(dirname "$grandparent")
    [[ "$layout_anchor" == /* && "$layout_anchor" != / ]] \
        || die "корень раннера не найден: $wt не лежит в <корень>/jobs/<домен>/<задача>"
    # worker.toml только проверяется существованием, содержимое не читается.
    [[ -f "$layout_anchor/worker.toml" && ! -L "$layout_anchor/worker.toml" ]] \
        || die "нет $layout_anchor/worker.toml: это не раннер"
    repo_key=$(basename "$git_common")
    repo_key=${repo_key%.git}
    [[ "$repo_key" =~ $name_re ]] || die "неверное имя репозитория в общем git: $git_common"
    [[ "$git_common" == "$layout_anchor/repos/$domain/$repo_key.git" ]] \
        || die "общий git $git_common не лежит в <корень>/repos/$domain раннера"
    cache_root="$layout_anchor/cache-fast/$domain/$repo_key"
    layout=runner
elif [[ "$(basename "$grandparent")" == .canterlot-jobs ]]; then
    repo_name=$(basename "$parent_of_job")
    [[ "$repo_name" =~ $name_re ]] || die "неверное имя репозитория в пути задачи: $repo_name"
    layout_anchor=$(dirname "$grandparent")
    if [[ "$(basename "$git_common")" == .git ]]; then
        primary=$(dirname "$git_common")
    else
        primary=$git_common
    fi
    [[ "$(dirname "$primary")" == "$layout_anchor" ]] \
        || die "общий git $git_common не связан с основной копией $layout_anchor/$repo_name"
    if [[ "$(basename "$primary")" != "$repo_name" \
        && "$(basename "$primary").git" != "$repo_name" ]]; then
        die "общий git $git_common не связан с основной копией $layout_anchor/$repo_name"
    fi
    cache_root="$grandparent/$repo_name/fast-cache"
    layout=carrier
else
    die "рабочая копия $wt не лежит ни в <корень>/jobs/<домен>/<задача>, ни в <родитель>/.canterlot-jobs/<репозиторий>/<задача>"
fi

# Никаких ссылок в цепочке от рабочей копии до якоря расположения и в кэшах:
# кэш по ссылке уводил бы сборку в чужую рабочую копию.
check_no_symlink_chain() {
    local dir=$1 cur
    while [[ "$dir" != "$layout_anchor" ]]; do
        [[ ! -L "$dir" ]] || die "ссылка в пути рабочей копии: $dir"
        cur=$(dirname "$dir")
        [[ "$cur" != "$dir" ]] || break
        dir=$cur
    done
    [[ ! -L "$layout_anchor" ]] || die "ссылка в пути рабочей копии: $layout_anchor"
}
check_no_symlink_chain "$wt"
[[ "$cache_root" != "$wt" && "$cache_root" != "$wt"/* ]] \
    || die "fast-кэш внутри рабочей копии задачи: $cache_root"
[[ "$cache_root" != "$git_common" && "$cache_root" != "$git_common"/* \
    && "$git_common" != "$cache_root"/* ]] \
    || die "fast-кэш пересекается с общим каталогом git: $cache_root и $git_common"
# Существующие компоненты пути кэша от якоря проверяются до любого mkdir -p:
# ссылка на промежуточном компоненте увела бы создание каталогов в чужое место,
# а висячая ссылка через -e не видна — нужен -L на каждом существующем звене.
cache_rel=${cache_root#"$layout_anchor"/}
cache_cur=$layout_anchor
old_ifs=$IFS
IFS='/'
# shellcheck disable=SC2086 # расщепление относительного пути кэша по компонентам — намеренное
for part in $cache_rel; do
    IFS=$old_ifs
    cache_cur="$cache_cur/$part"
    [[ ! -L "$cache_cur" ]] || die "ссылка в пути fast-кэша: $cache_cur"
    IFS='/'
done
IFS=$old_ifs
[[ -e "$cache_root" ]] || mkdir -p "$cache_root"
[[ -d "$cache_root" && ! -L "$cache_root" ]] || die "fast-кэш не каталог или ссылка: $cache_root"
for sub in cargo target npm; do
    if [[ -e "$cache_root/$sub" || -L "$cache_root/$sub" ]]; then
        [[ -d "$cache_root/$sub" && ! -L "$cache_root/$sub" ]] \
            || die "fast-кэш $cache_root/$sub не каталог или ссылка"
    fi
done
mkdir -p "$cache_root/cargo" "$cache_root/target" "$cache_root/npm"
[[ ! -L "$wt/target" ]] || die "ссылка в рабочей копии: $wt/target"
[[ ! -L "$wt/.fast-out" ]] || die "ссылка в рабочей копии: $wt/.fast-out"
# Каталог сборки монтируется поверх $wt/target, а результат пишется в
# $wt/.fast-out: отслеживаемое git содержимое под этими путями было бы
# подменено кэшем или результатами прогона.
tracked_unsafe=$(git ls-files -- target .fast-out) || die 'git ls-files не работает'
[[ -z "$tracked_unsafe" ]] \
    || die "target или .fast-out отслеживаются git, быстрый прогон поверх них небезопасен: $tracked_unsafe"

dockerfile="$wt/docker/gate/Dockerfile"
in_container="$wt/scripts/gate/in-container.sh"
[[ -f "$dockerfile" && -f "$in_container" ]] \
    || die 'в рабочей копии нет docker/gate/Dockerfile или scripts/gate/in-container.sh'
rust_version=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)
[[ -n "$rust_version" ]] || die 'в rust-toolchain.toml нет channel'
image_tag=$({ cat "$dockerfile" rust-toolchain.toml; } | sha256sum | cut -c1-12)
image="canterlot-gate:$image_tag"

out="$wt/.fast-out"
mkdir -p "$out"
[[ -d "$out" && ! -L "$out" ]] || die "каталог результата не каталог или ссылка: $out"
[[ -z "$(ls -A "$out")" ]] || die "каталог $out не пуст: результат прежнего запуска не перезаписывается"

# Быстрый маршрут сети хоста не получает: ни --network host, ни пересылки
# прокси облака — только обычные статические раннеры/VM и эксклюзивность кэша
# арендой gate из job_run.

# Ограничения: хосту остаются 2 ядра и 4 ГБ. pids 8192, init, shm и SYS_PTRACE — по тем же
# причинам, что в scripts/gate/runner-gate.sh (супервизоры, strace в тестах).
cpus=$(($(nproc) - 2))
((cpus >= 1)) || cpus=1
mem_mb=$(($(free -m | awk '/^Mem:/{print $2}') - 4096))
((mem_mb >= 2048)) || mem_mb=2048
tmpfs_size=8g

log "fast $sha12 (base ${base:0:12}), расположение $layout, образ $image (Rust $rust_version)"
if "$docker_cmd" image inspect "$image" >/dev/null 2>&1; then
    log 'образ уже есть'
else
    "$docker_cmd" build -t "$image" \
        --build-arg "RUST_VERSION=$rust_version" \
        -f "$dockerfile" "$wt/docker/gate" || die 'не удалось собрать образ'
fi

run_id="$sha12-$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')"
name="canterlot-fast-$run_id"
# Прерывание (задачу отменили или вышел таймаут): убирается только свой контейнер,
# по точному имени; каталоги хоста скрипт не удаляет.
on_signal() {
    local code=$1
    trap '' INT TERM
    log "сигнал: убираю контейнер $name"
    "$docker_cmd" rm -f "$name" >/dev/null 2>&1 || true
    exit "$code"
}
# Хвост — обход ошибки разбора bash 5.2 (traps.sh), поэтому on_signal обязан кончаться exit.
trap 'on_signal 130'"${SIGNAL_TRAP_TAIL}" INT
trap 'on_signal 143'"${SIGNAL_TRAP_TAIL}" TERM

run_args=(
    --rm --init --name "$name"
    --user "$(id -u):$(id -g)"
    --cpus "$cpus" --memory "${mem_mb}m" --pids-limit 8192
    --shm-size=2g
    --cap-add SYS_PTRACE
    # Свой tmpfs на /tmp, exec и размер — как в scripts/gate/runner-gate.sh.
    --tmpfs "/tmp:exec,size=$tmpfs_size"
    -v "$wt:/src"
    -v "$git_common:$git_common:ro"
    -v "$cache_root/cargo:/cache/cargo"
    -v "$cache_root/target:/src/target"
    -v "$cache_root/npm:/cache/npm"
    -v "$out:/out"
    -v "$in_container:/build/in-container.sh:ro"
    -e CARGO_HOME=/cache/cargo
    -e npm_config_cache=/cache/npm
    -e CANTERLOT_GATE_CONTAINER=1
    -e CANTERLOT_FAST_CONTAINER=1
    -w /src
)
log "контейнер $name: --cpus $cpus --memory ${mem_mb}m"
gate_code=0
setsid -w "$docker_cmd" create "${run_args[@]}" "$image" \
    bash /build/in-container.sh --src /src --out /out --sha "$sha12" \
    --fast --base "$base" --head "$sha" \
    >/dev/null || gate_code=$?
if ((gate_code == 0)); then
    "$docker_cmd" start --attach "$name" &
    run_pid=$!
    wait "$run_pid" || gate_code=$?
fi
# Даже если контейнер оборвался до записи result.txt, показываем уцелевший
# журнал. Как и при сверке ниже, не читаем ссылку или специальный файл.
if [[ -f "$out/check.log" && ! -L "$out/check.log" ]]; then
    tail_lines=80
    tail -n "$tail_lines" "$out/check.log" || true
    if ((gate_code)); then
        # При двух сбоях check.sh дописывает до 80 строк линта после nextest.
        # Вернём в конец сообщения первые признаки сбоя из непоказанной части.
        # nextest повторяет падения после Summary. В выдержке сравниваем
        # только блоки целиком (заголовок и контекст), не отдельные строки.
        head -n "-$tail_lines" "$out/check.log" | awk '
            function emit(line) {
                if (count >= 12) return
                if (++count == 1) print "\n--- earlier in .fast-out/check.log ---"
                print line
            }
            function flush(    i) {
                if (n && !(block in seen)) {
                    seen[block] = 1
                    for (i = 1; i <= n; i++) emit(lines[i])
                }
                n = 0
                block = ""
            }
            count >= 12 { next }
            /^[[:space:]]*(FAIL|LEAK-FAIL|TIMEOUT|EXEC-FAIL|ABORT|SIG[A-Z0-9]+) \[/ {
                flush()
                lines[++n] = $0
                block = $0
                show = NR
                next
            }
            /^[[:space:]]*Summary \[/ { flush(); show = 0; next }
            /^error(\[.*\])?:/ { flush(); show = NR + 3 }
            /panicked at/ { show = NR + 3 }
            NR <= show && n < 12 {
                if (!n) emit($0)
                else {
                    lines[++n] = $0
                    block = block "\n" $0
                }
            }
            END { flush() }
        ' || true
    fi
    printf '\n'
fi
log "fast завершился с кодом $gate_code"

# Результат сверяется с задачей: обе SHA и код в result.txt обязаны совпасть с
# запуском, иначе зелёным его не засчитывают, даже при коде контейнера 0.
# Файлы обязаны быть обычными и не ссылками до чтения и дописывания: ссылка из
# контейнера увела бы чтение и append за пределы рабочей копии.
[[ -f "$out/result.txt" && ! -L "$out/result.txt" ]] \
    || die 'fast не оставил обычный result.txt в .fast-out (нет файла или ссылка)'
[[ -f "$out/check.log" && ! -L "$out/check.log" ]] \
    || die 'fast не оставил обычный check.log в .fast-out (нет файла или ссылка)'
for key in head base exit; do
    [[ $(grep -c "^$key=" "$out/result.txt") == 1 ]] \
        || die "result.txt: поле $key должно встречаться ровно один раз"
done
result_head=$(awk -F '=' '$1=="head"{print $2; exit}' "$out/result.txt")
result_base=$(awk -F '=' '$1=="base"{print $2; exit}' "$out/result.txt")
result_exit=$(awk -F '=' '$1=="exit"{print $2; exit}' "$out/result.txt")
[[ "$result_head" == "$sha" ]] || die "result.txt называет head «${result_head:-пусто}», а не $sha"
[[ "$result_base" == "$base" ]] || die "result.txt называет base «${result_base:-пусто}», а не $base"
[[ "$result_exit" == "$gate_code" ]] \
    || die "result.txt называет exit «${result_exit:-пусто}», а контейнер дал $gate_code"
printf 'runner=%s\n' "${CANTERLOT_RUNNER_NAME:-${HOSTNAME%%.*}}" >>"$out/result.txt"
((gate_code == 0)) || exit "$gate_code"
