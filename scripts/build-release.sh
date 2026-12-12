#!/usr/bin/env bash
# Собирает выпуск Canterlot один раз в контейнере Debian 13 на удалённой
# сборочной машине и кладёт готовый dist/<sha12> в эту рабочую копию — оттуда его
# берут выкат и scripts/publish-release.sh.
#
#   scripts/build-release.sh vX.Y.Z            сборка на CANTERLOT_BUILD_HOST (по умолчанию canterlot-build)
#   scripts/build-release.sh vX.Y.Z --local    та же сборка на локальном docker (для проверки)
#   scripts/build-release.sh --gate            проверочная сборка HEAD на локальном docker без тега:
#                                              тот же контейнер и те же проверки состава, но ничего
#                                              не публикуется и dist не остаётся; её зовёт гейт,
#                                              когда менялись входы сборки выпуска
#   scripts/build-release.sh --candidate       закрытая подготовка раздельного выпуска: HEAD без
#                                              тега, тот же контейнер и проверки, настоящий dist
#                                              остаётся, но origin, тег и публикация не трогаются
#
# Почему контейнер: сборочная машина — Arch с glibc 2.44, а прод — Debian 13 с
# glibc 2.41. Сборка в debian:trixie даёт бинарники, которые запускаются на проде.
#
# Тег обязан быть локально и на origin. Полный прогон проверок на коммите уже
# прошёл: скрипт только собирает и проверяет состав dist (см.
# scripts/release-build/in-container.sh). Каталог dist можно задать в
# CANTERLOT_DIST_ROOT (по умолчанию .superpowers/deploy/dist этой рабочей копии).
set -euo pipefail
export LC_ALL=C

usage() {
    echo "Использование: scripts/build-release.sh vX.Y.Z [--local] | scripts/build-release.sh --gate | scripts/build-release.sh --candidate" >&2
}
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"

# Значения своего стенда — в необязательном .superpowers/site.env; файл задаёт
# только переменные, которых нет в окружении, и перекрывает умолчания ниже.
site_env=${CANTERLOT_SITE_ENV:-$repo/.superpowers/site.env}
if [[ -f "$site_env" ]]; then
    # shellcheck disable=SC1090 # файл стенда, путь задаётся снаружи
    source "$site_env"
fi
dockerfile="$repo/docker/release-build/Dockerfile"
in_container="$repo/scripts/release-build/in-container.sh"
tag=""
mode=remote
gate_build=0
candidate_build=0
gate_note=""
src_prefix=""
while (($#)); do
    case "$1" in
        --local) mode=local ;;
        --gate) gate_build=1; mode=local; gate_note=" (проверочная сборка гейта)"; src_prefix="gate-" ;;
        --candidate) candidate_build=1; mode=local; gate_note=" (закрытая подготовка кандидата)"; src_prefix="candidate-" ;;
        -h | --help) usage; exit 0 ;;
        v[0-9]*.[0-9]*.[0-9]*) tag=$1 ;;
        *) usage; exit 2 ;;
    esac
    shift
done
if ((gate_build && candidate_build)); then
    echo "--gate и --candidate не сочетаются" >&2
    usage
    exit 2
fi

started=$SECONDS
phase() { printf '\n==> %s\n' "$1"; phase_started=$SECONDS; }
phase_done() { printf '    %s: %ds\n' "$1" $((SECONDS - phase_started)); }
log() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }
die() { printf '[%s] FATAL: %s\n' "$(date -u +%H:%M:%S)" "$*" >&2; exit 1; }
q() { printf '%q' "$1"; }

# Флаги CMake для transcribe.cpp: без подстройки под сборочную машину и без
# системного BLAS. CUDA не включается: служба речи собирается без неё, а ONNX
# Runtime грузится на хосте в рантайме. Флаги входят в ключ кэша нативной сборки,
# поэтому смена флагов не переиспользует старые объекты; целиком строку можно
# перекрыть CANTERLOT_TRANSCRIBE_CMAKE_ARGS (проверка инвалидации, отладка).
default_native_settings="-DGGML_NATIVE=OFF -DTRANSCRIBE_USE_SYSTEM_BLAS=OFF"

phase "проверка предусловий"
if ((gate_build || candidate_build)); then
    # Проверочная сборка берёт HEAD и версию из Cargo.toml; тег, origin и dist ей не нужны.
    [[ -z "$tag" ]] || { echo "--gate и --candidate не сочетаются с тегом" >&2; usage; exit 2; }
    version=$(sed -n 's/^version = "\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
    [[ -n "$version" ]] || die "в Cargo.toml нет версии [workspace.package]"
    if ((candidate_build)); then
        tag="candidate-v$version"
    else
        tag="gate-v$version"
    fi
else
    [[ -n "$tag" ]] || { usage; exit 2; }
    [[ "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]] || { echo "неверный тег: $tag (ожидался vX.Y.Z)" >&2; exit 2; }
    version=${BASH_REMATCH[1]}
fi
[[ -f "$dockerfile" && -f "$in_container" ]] || die "в $repo нет docker/release-build/Dockerfile или scripts/release-build/in-container.sh"
[[ -f "$repo/rust-toolchain.toml" ]] || die "в $repo нет rust-toolchain.toml"
if ((gate_build || candidate_build)); then
    rev=HEAD
    [[ -z "$(git -C "$repo" status --porcelain)" ]] || die "рабочая копия грязная: сборка берёт только закоммиченный HEAD"
else
    git -C "$repo" rev-parse --verify --quiet "refs/tags/$tag" >/dev/null \
        || die "локального тега $tag нет: сначала поставьте и запушьте его"
    rev=$tag
fi
commit=$(git -C "$repo" rev-parse --verify "$rev^{commit}")
commit_time=$(git -C "$repo" log -1 --format=%ct "$commit")
sha12=$(git -C "$repo" rev-parse --short=12 "$rev^{commit}")
dist_root=${CANTERLOT_DIST_ROOT:-.superpowers/deploy/dist}
dist="$dist_root/$sha12"
((gate_build)) || [[ ! -e "$dist" ]] || die "каталог $dist уже существует: выпуск уже собран (удалите его вручную, если нужна пересборка)"
docker_cmd=${CANTERLOT_DOCKER:-docker}
if [[ "$mode" == local ]]; then
    command -v "$docker_cmd" >/dev/null || die "нет docker ($docker_cmd): --local собирает на этой машине"
else
    host=${CANTERLOT_BUILD_HOST:-canterlot-build}
    command -v ssh >/dev/null || die "нет ssh"
fi
log "выпуск $tag ($sha12), режим $mode$gate_note"
phase_done "предусловия"

# Тег на origin должен указывать на тот же коммит, иначе соберём не то, что опубликуем.
if ((gate_build || candidate_build)); then
    log "проверка тега на origin пропущена: сборка ничего не публикует и не ставит тег"
else
    phase "проверка тега на origin"
    if ! refs=$(git -C "$repo" ls-remote --tags origin "refs/tags/$tag" "refs/tags/$tag^{}" 2>&1); then
        die "не удалось прочитать теги origin: $refs"
    fi
    remote_commit=""
    direct_commit=""
    while read -r oid ref; do
        [[ -n "${oid:-}" ]] || continue
        case "$ref" in
            "refs/tags/$tag^{}") remote_commit=$oid ;;
            "refs/tags/$tag") direct_commit=$oid ;;
        esac
    done <<<"$refs"
    [[ -n "$remote_commit" ]] || remote_commit=$direct_commit
    [[ "$remote_commit" == "$commit" ]] || die "на origin тег $tag указывает на '${remote_commit:-ничего}', а локально на $commit"
    log "origin: $tag -> $commit"
    phase_done "тег на origin"
fi

# --- удалённая машина ---
remote() { ssh -n -o BatchMode=yes -o ConnectTimeout=15 "$host" "$1" </dev/null; }
remote_home=""
remote_repo=""
remote_base=""
remote_wt=""
remote_tools=""

if [[ "$mode" == remote ]]; then
    phase "сборочная машина $host"
    # shellcheck disable=SC2016 # $HOME раскрывает удалённый shell
    remote_home=$(remote 'printf %s "$HOME"') || die "ssh $host не отвечает"
    [[ "$remote_home" == /* && "$remote_home" != *$'\n'* ]] || die "странный HOME на $host: '$remote_home'"
    remote_repo="$remote_home/canterlot.git"
    remote_base="$remote_home/release"
    remote_wt="$remote_base/src-$sha12"
    remote_tools="$remote_base/tools"
    remote 'command -v git >/dev/null && command -v docker >/dev/null && command -v tar >/dev/null' \
        || die "на $host нет git, docker или tar"
    [[ "$(remote "git --git-dir $(q "$remote_repo") rev-parse --is-bare-repository 2>/dev/null")" == "true" ]] \
        || die "на $host нет bare-репозитория $remote_repo"
    remote "docker info >/dev/null 2>&1" || die "docker на $host не работает"
    phase_done "сборочная машина"

    phase "отправка тега"
    git -C "$repo" push --quiet "$host:canterlot.git" "refs/tags/$tag:refs/tags/$tag" \
        || die "не удалось отправить тег $tag на $host"
    log "тег $tag отправлен в $remote_repo"
    phase_done "отправка тега"
fi

# --- чистая рабочая копия на коммите тега ---
phase "чистая рабочая копия"
if [[ "$mode" == remote ]]; then
    # shellcheck disable=SC2016 # $wt раскрывает удалённый shell
    cmd=$(printf 'set -e; wt=%q; if [ -e "$wt" ]; then git --git-dir %q worktree remove --force "$wt"; fi; git --git-dir %q worktree prune; mkdir -p %q; git --git-dir %q worktree add --detach "$wt" %q; mkdir -p "$wt/.release-out"' \
        "$remote_wt" "$remote_repo" "$remote_repo" "$remote_base" "$remote_repo" "$commit")
    remote "$cmd" || die "не удалось создать рабочую копию $remote_wt на $host"
    src="$remote_wt"
else
    common=$(cd "$repo" && cd "$(git rev-parse --git-common-dir)" && pwd)
    worktree_parent="$common/canterlot-release-build"
    src="$worktree_parent/src-$src_prefix$sha12"
    mkdir -p "$worktree_parent"
    if [[ -e "$src" ]]; then
        git -C "$repo" worktree remove --force "$src" || die "не удалось убрать старую рабочую копию $src"
    fi
    git -C "$repo" worktree prune
    git -C "$repo" worktree add --detach "$src" "$commit" >/dev/null
    mkdir -p "$src/.release-out"
fi
if [[ "$mode" == remote ]]; then
    [[ "$(remote "git -C $(q "$src") rev-parse --short=12 HEAD")" == "$sha12" ]] \
        || die "рабочая копия $src не на $sha12"
    dirty=$(remote "git -C $(q "$src") status --porcelain") || die "не удалось проверить чистоту $src"
else
    [[ "$(git -C "$src" rev-parse --short=12 HEAD)" == "$sha12" ]] || die "рабочая копия $src не на $sha12"
    dirty=$(git -C "$src" status --porcelain)
fi
[[ -z "$dirty" ]] || die "рабочая копия $src грязная"
log "источник: $src"
phase_done "рабочая копия"

# --- образ ---
phase "сборочный образ"
rust_version=$(git -C "$repo" show "$rev:rust-toolchain.toml" | sed -n 's/^channel = "\(.*\)"/\1/p')
[[ -n "$rust_version" ]] || die "в rust-toolchain.toml тега $tag нет channel"
image_tag=$({ cat "$dockerfile"; git -C "$repo" show "$rev:rust-toolchain.toml"; } | sha256sum | cut -c1-12)
image="canterlot-release-build:$image_tag"
log "образ $image (Rust $rust_version)"
if [[ "$mode" == remote ]]; then
    remote "mkdir -p $(q "$remote_tools")" || die "не удалось создать $remote_tools"
    # Dockerfile и in-container.sh берутся из ЭТОЙ рабочей копии: тег может быть
    # старше сборочного инструмента (первая сборка v1.16.1 именно такая).
    ssh -o BatchMode=yes -o ConnectTimeout=15 "$host" "cat > $(q "$remote_tools/Dockerfile")" <"$dockerfile" \
        || die "не удалось скопировать Dockerfile на $host"
    ssh -o BatchMode=yes -o ConnectTimeout=15 "$host" "cat > $(q "$remote_tools/in-container.sh")" <"$in_container" \
        || die "не удалось скопировать in-container.sh на $host"
    if remote "docker image inspect $(q "$image") >/dev/null 2>&1"; then
        log "образ уже есть на $host"
    else
        cmd=$(printf 'docker build -t %q --build-arg %q -f %q %q' \
            "$image" "RUST_VERSION=$rust_version" "$remote_tools/Dockerfile" "$remote_tools")
        remote "$cmd" || die "не удалось собрать образ на $host"
    fi
    script_path="$remote_tools/in-container.sh"
    cache_root="$remote_base/cache"
else
    if "$docker_cmd" image inspect "$image" >/dev/null 2>&1; then
        log "образ уже есть на этой машине"
    else
        "$docker_cmd" build -t "$image" --build-arg "RUST_VERSION=$rust_version" \
            -f "$dockerfile" "$repo/docker/release-build" || die "не удалось собрать образ"
    fi
    script_path="$in_container"
    cache_root=${CANTERLOT_BUILD_CACHE:-$HOME/.cache/canterlot-release-build}
fi
phase_done "образ"

# --- кэши ---
# Нативные объекты transcribe.cpp/ggml (CMake) зависят от образа и флагов,
# а не от версии Canterlot: у каждого их набора свой каталог target/<ключ>. Смена
# образа или флагов начинает нативную часть заново, а не подмешивает чужие .o.
phase "кэш сборки"
cache_helper="$repo/scripts/release-build/cache.sh"
[[ -f "$cache_helper" ]] || die "в $repo нет scripts/release-build/cache.sh"
[[ "$cache_root" == /* && "$cache_root" != "/" ]] || die "странный каталог кэша: '$cache_root'"
if [[ "$mode" == remote ]]; then
    image_id=$(remote "docker image inspect --format '{{.Id}}' $(q "$image")") \
        || die "не удалось прочитать id образа $image на $host"
else
    image_id=$("$docker_cmd" image inspect --format '{{.Id}}' "$image") \
        || die "не удалось прочитать id образа $image"
fi
native_settings=${CANTERLOT_TRANSCRIBE_CMAKE_ARGS:-$default_native_settings}
native_key=$(bash "$cache_helper" key "$image_id" "$native_settings") \
    || die "не удалось посчитать ключ кэша нативной сборки"
cargo_cache="$cache_root/cargo"
npm_cache="$cache_root/npm"
target_root="$cache_root/target"
native_target="$target_root/$native_key"
lock_file="$cache_root/.build.lock"
log "кэш нативной сборки: $native_target (образ ${image_id#sha256:}, флаги: $native_settings)"
if [[ "$mode" == remote ]]; then
    remote "mkdir -p $(q "$cargo_cache") $(q "$npm_cache") $(q "$target_root") $(q "$native_target")" \
        || die "не удалось создать кэши в $cache_root на $host"
    ssh -o BatchMode=yes -o ConnectTimeout=15 "$host" "cat > $(q "$remote_tools/cache.sh")" <"$cache_helper" \
        || die "не удалось скопировать cache.sh на $host"
    remote 'command -v flock >/dev/null' || die "на $host нет flock"
else
    mkdir -p "$cargo_cache" "$npm_cache" "$target_root" "$native_target"
    command -v flock >/dev/null || die "нет flock: без блокировки две сборки могут писать в один кэш"
fi
phase_done "кэш"

# --- сборка в контейнере ---
# flock на каталоге кэша держится до уборки чужих ключей: вторая сборка с тем же
# кэшем ждёт, а не пишет в те же каталоги и не удаляет чужой свежий target.
phase "сборка в контейнере"
if [[ "$mode" == remote ]]; then
    # $(id -u) должен раскрыться на сборочной машине, поэтому строка собирается
    # здесь, а значения путей проходят через %q.
    # shellcheck disable=SC2016 # $(id -u) раскрывает удалённый shell
    cmd=$(printf 'set -e; exec 9>%q; flock 9; docker run --rm --user "$(id -u):$(id -g)" --cpus 24 --memory 40g --pids-limit 4096 -v %q:/src -v %q:/cache/cargo -v %q:/cache/target -v %q:/cache/npm -v %q:/out -v %q:/build/in-container.sh:ro -e CARGO_HOME=/cache/cargo -e CARGO_TARGET_DIR=/cache/target -e npm_config_cache=/cache/npm -e %q -e %q -e %q -e %q -w /src %q bash /build/in-container.sh --src /src --out /out --sha %q --commit %q; bash %q prune %q %q || echo "    ВНИМАНИЕ: старые кэши нативной сборки не убраны"' \
        "$lock_file" "$src" "$cargo_cache" "$native_target" "$npm_cache" "$src/.release-out" "$script_path" \
        "SITE_ORIGIN=${CANTERLOT_SITE_ORIGIN:-https://hub.example.com}" \
        "WSS_ORIGIN=${CANTERLOT_WSS_ORIGIN:-wss://hub.example.com}" \
        "TRANSCRIBE_CMAKE_ARGS=$native_settings" "SOURCE_DATE_EPOCH=$commit_time" "$image" "$sha12" "$commit" \
        "$remote_tools/cache.sh" "$target_root" "$native_key")
    remote "$cmd" || die "сборка в контейнере на $host не удалась"
else
    exec {cache_lock_fd}>"$lock_file"
    flock "$cache_lock_fd"
    log "кэш $cache_root заблокирован"
    "$docker_cmd" run --rm --user "$(id -u):$(id -g)" --cpus 24 --memory 40g --pids-limit 4096 \
        -v "$src:/src" \
        -v "$cargo_cache:/cache/cargo" \
        -v "$native_target:/cache/target" \
        -v "$npm_cache:/cache/npm" \
        -v "$src/.release-out:/out" \
        -v "$script_path:/build/in-container.sh:ro" \
        -e CARGO_HOME=/cache/cargo \
        -e CARGO_TARGET_DIR=/cache/target \
        -e npm_config_cache=/cache/npm \
        -e "SITE_ORIGIN=${CANTERLOT_SITE_ORIGIN:-https://hub.example.com}" \
        -e "WSS_ORIGIN=${CANTERLOT_WSS_ORIGIN:-wss://hub.example.com}" \
        -e "TRANSCRIBE_CMAKE_ARGS=$native_settings" \
        -e "SOURCE_DATE_EPOCH=$commit_time" \
        -w /src \
        "$image" \
        bash /build/in-container.sh --src /src --out /out --sha "$sha12" --commit "$commit" \
        || die "сборка в контейнере не удалась"
    bash "$cache_helper" prune "$target_root" "$native_key" \
        || log "ВНИМАНИЕ: старые кэши нативной сборки в $target_root не убраны"
    exec {cache_lock_fd}>&-
fi
phase_done "сборка в контейнере"

# --- перенос результата ---
phase "перенос результата"
mkdir -p "$dist_root"
staging="$dist.partial.$$"
[[ ! -e "$staging" ]] || die "временный каталог $staging уже существует"
mkdir -p "$staging"
if [[ "$mode" == remote ]]; then
    ssh -o BatchMode=yes -o ConnectTimeout=15 "$host" "tar -C $(q "$src/.release-out") -cf - ." \
        | tar -C "$staging" -xf - || die "не удалось перенести результат с $host"
else
    cp -a "$src/.release-out/." "$staging/" || die "не удалось скопировать результат из $src/.release-out"
fi
log "результат во временном каталоге $staging"
phase_done "перенос результата"

# --- проверка на этой машине ---
phase "проверка на этой машине"
[[ -f "$staging/SHA256SUMS" ]] || die "в $staging нет SHA256SUMS"
(cd "$staging" && sha256sum --quiet -c SHA256SUMS) || die "$staging не сходится с SHA256SUMS"
grep -qx "sha=$sha12" "$staging/RELEASE" || die "$staging/RELEASE собран не из $sha12"
grep -qx "source=$commit" "$staging/RELEASE" || die "$staging/RELEASE собран не из $commit"
top=$(find "$staging" -mindepth 1 -maxdepth 1 -printf '%f\n' | sort)
# Точный состав верхнего уровня: при расхождении видно, чего не хватает или что лишнее.
want_top=$(printf '%s\n' EXPECT RELEASE SHA256SUMS csp.txt ctl hub publish synthetic web worker | sort)
[[ "$top" == "$want_top" ]] || die "неожиданный состав $staging: $(printf '%s' "$top" | tr '\n' ' ')"
for f in hub/bin/canterlot-hub hub/bin/canterlot-speech worker/bin/canterlot-worker synthetic/bin/canterlot-worker \
    web/200.html web/_app/version.json csp.txt EXPECT; do
    [[ -f "$staging/$f" ]] || die "в $staging нет $f"
done
[[ ! -e "$staging/web/web" ]] || die "в $staging/web лишний уровень web/"
[[ "$(jq -r .version "$staging/web/_app/version.json")" == "$sha12" ]] || die "web/_app/version.json не $sha12"
[[ -f "$staging/ctl/bin/canterlot" ]] || die "в $staging нет утилиты canterlot"
for f in install.sh SHA256SUMS "canterlot-hub-$version-x86_64-linux-gnu.tar.gz" \
    "canterlot-worker-$version-x86_64-linux-gnu.tar.gz" "canterlot-web-$version.tar.gz" \
    "canterlot-csp-$version.txt" "canterlot-$version-x86_64-linux.tar.gz"; do
    [[ -f "$staging/publish/$f" ]] || die "в $staging/publish нет $f"
done
(cd "$staging/publish" && sha256sum --quiet -c SHA256SUMS) || die "$staging/publish не сходится с SHA256SUMS"
for bin in hub/bin/canterlot-hub worker/bin/canterlot-worker; do
    got=$("$staging/$bin" --version | awk '{print $NF}')
    [[ "$got" == "$version" ]] || die "$bin --version = $got, ожидалась $version"
done
log "файлов: $(find "$staging" -type f | wc -l), SHA256SUMS и RELEASE сходятся"
phase_done "проверка"

if ((gate_build)); then
    rm -rf -- "$staging"
    log "проверочная сборка $sha12 прошла: состав и суммы сходятся, результат не сохранён"
else
    mv "$staging" "$dist" || die "не удалось переименовать $staging в $dist"
    if ((candidate_build)); then
        log "кандидат готов: $dist (тег не поставлен, ничего не отправлено)"
    else
        log "выпуск готов: $dist"
    fi
fi

# --- уборка ---
phase "уборка"
if [[ "$mode" == remote ]]; then
    cmd=$(printf 'git --git-dir %q worktree remove --force %q && git --git-dir %q worktree prune' \
        "$remote_repo" "$remote_wt" "$remote_repo")
    if remote "$cmd"; then
        log "рабочая копия $remote_wt удалена на $host"
    else
        log "ВНИМАНИЕ: не удалось удалить $remote_wt на $host; уберите её вручную: git --git-dir $remote_repo worktree remove --force $remote_wt"
    fi
else
    if git -C "$repo" worktree remove --force "$src"; then
        rmdir "$worktree_parent" 2>/dev/null || true
        log "рабочая копия $src удалена"
    else
        log "ВНИМАНИЕ: не удалось удалить рабочую копию $src; уберите её: git -C $repo worktree remove --force $src"
    fi
fi
phase_done "уборка"

if ((gate_build)); then
    printf '\nготово за %ds: проверочная сборка %s\n' $((SECONDS - started)) "$sha12"
elif ((candidate_build)); then
    printf '\nготово за %ds: кандидат %s\n' $((SECONDS - started)) "$dist"
else
    printf '\nготово за %ds: %s\n' $((SECONDS - started)) "$dist"
fi
