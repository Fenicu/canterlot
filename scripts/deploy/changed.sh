# shellcheck shell=bash
# Решает, затронул ли diff обвязку scripts/deploy: гонять ли её тестовый набор.
# Подключается через source.
#
#   deploy_tests_needed fast BASE   diff от merge-base BASE плюс неотслеживаемые
#   deploy_tests_needed all         diff от последнего тега vX.Y.Z, не стоящего на HEAD;
#                                   такого тега нет — гнать
#   release_build_needed [BASE]     то же для настоящей сборки выпуска (шаг гейта)
#
# 0 — гнать наборы, 1 — пропустить.
#
# scripts/build-release.sh в наборах подменён, а scripts/gate.sh они не запускают,
# поэтому эти два в список не входят. Скрипты публикации и compose-установки, которые
# зовёт ship, наборы гоняют настоящими.

deploy_path() {
    case "$1" in
        scripts/deploy/* | scripts/release.sh | scripts/check-proxy.sh | scripts/check-version.sh | scripts/lease.sh | \
            scripts/publish-release.sh | scripts/compose/* | docker/compose/build-*.sh)
            return 0
            ;;
    esac
    return 1
}

deploy_changed() {
    local path
    while IFS= read -r path; do
        [[ -n "$path" ]] || continue
        deploy_path "$path" && return 0
    done
    return 1
}

# База режима all — последний тег выпуска, который НЕ стоит на самом HEAD. На уже помеченном
# коммите (ship ставит тег первой фазой; тег руками до гейта) собственный тег дал бы
# пустой diff, и гейт записал бы deploy_exit=skipped для коммита, меняющего обвязку.
# Нет родителя или более раннего тега — сравнивать не с чем: код 1.
release_base() {
    if git describe --tags --exact-match --match 'v[0-9]*' HEAD >/dev/null 2>&1; then
        git describe --tags --abbrev=0 --match 'v[0-9]*' 'HEAD^' 2>/dev/null
    else
        git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null
    fi
}

deploy_tests_needed() {
    local mode=${1:-} base=${2:-} paths
    if [[ "$mode" == all ]]; then
        base=$(release_base) || return 0
    fi
    [[ -n "$base" ]] || return 0
    paths=$({ git diff --name-only "$base"; git ls-files --others --exclude-standard; } | sort -u) || return 0
    deploy_changed <<<"$paths"
}

# Входы настоящей сборки выпуска (scripts/build-release.sh в контейнере): сам сборочный
# инструмент, образ, служба речи (transcribe.cpp собирается CMake) и параметры тулчейна.
# Cargo.lock отдельно: версия выпуска правит в нём строки своих крейтов в каждом выпуске,
# а сборку C-зависимостей меняют только чужие пакеты (см. release_lock_changed).
release_build_path() {
    case "$1" in
        scripts/release-build/* | scripts/build-release.sh | docker/release* | \
            crates/canterlot-speech/* | rust-toolchain.toml | .cargo/*)
            return 0
            ;;
    esac
    return 1
}

# Пакеты Cargo.lock без крейтов самого репозитория (name = "canterlot-…"), чтобы их версия
# при выпуске не считалась сменой зависимостей.
release_lock_packages() {
    awk 'BEGIN { RS = ""; ORS = "\n\n" } $0 !~ /^\[\[package\]\]\nname = "canterlot-/'
}

# 0 — внешние зависимости в Cargo.lock отличаются от базы (или базу прочесть нельзя).
release_lock_changed() {
    local base=$1 before after
    [[ -f Cargo.lock ]] || return 1
    before=$(git show "$base:Cargo.lock" 2>/dev/null | release_lock_packages) || return 0
    after=$(release_lock_packages <Cargo.lock)
    [[ "$before" != "$after" ]]
}

# 0 — настоящая сборка выпуска нужна: с последнего тега выпуска (как у наборов выката) менялись
# её входы или внешние зависимости Rust. Нет тега — нужна.
#   release_build_needed [BASE]   BASE по умолчанию — release_base
release_build_needed() {
    local base=${1:-} path
    if [[ -z "$base" ]]; then
        base=$(release_base) || return 0
    fi
    while IFS= read -r path; do
        [[ -n "$path" ]] || continue
        release_build_path "$path" && return 0
    done < <({ git diff --name-only "$base"; git ls-files --others --exclude-standard; } | sort -u)
    release_lock_changed "$base"
}

# Пути, чьи быстрые проверки в scripts/check.sh нуждаются в настоящем Docker
# (тест caddy образа web, `docker compose config`, сборка слоёв из scratch):
# без него они молча пропускаются, поэтому diff по ним быстрый прогон в
# контейнере не засчитывает, а направляет на локальную проверку с Docker.
fast_docker_path() {
    case "$1" in
        docker/compose/* | scripts/compose/* | scripts/compose-e2e/* | cli/* | \
            scripts/install-tools.sh | crates/canterlot-ctl/src/render.rs | \
            crates/canterlot-ctl/tests/golden/*)
            return 0
            ;;
    esac
    return 1
}

# 0 — diff от BASE (плюс неотслеживаемое) затрагивает пути выше; 1 — не затрагивает;
# 2 — diff вычислить не удалось. Вызывающий в быстром маршруте код 2 обязан
# трактовать отказом, а не разрешением: тихая ошибка git не должна давать зелёный.
fast_docker_changed() {
    local base=${1:-} path paths diff_paths untracked
    [[ -n "$base" ]] || return 2
    # По отдельности и с проверкой каждого: группа { diff; ls-files; } прячет
    # код diff за успешным ls-files, и битая база выглядела бы чистым diff.
    diff_paths=$(git diff --name-only "$base") || return 2
    untracked=$(git ls-files --others --exclude-standard) || return 2
    paths=$(printf '%s\n%s\n' "$diff_paths" "$untracked" | sort -u)
    while IFS= read -r path; do
        [[ -n "$path" ]] || continue
        fast_docker_path "$path" && return 0
    done <<<"$paths"
    return 1
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    if deploy_tests_needed "$@"; then
        echo run
    else
        echo skip
    fi
fi
