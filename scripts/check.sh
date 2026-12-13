#!/usr/bin/env bash
# Проверка перед сдачей работы.
#   scripts/check.sh           полная: Rust и web, смотрит только то, что затронуто относительно main
#   scripts/check.sh --fast    быстрая для небольшой правки: fmt, clippy, тесты изменённых крейтов, web check и vitest по diff;
#                              храповик флейковых паттернов и его самотесты идут в обоих режимах
#   scripts/check.sh --all     полная без учёта путей
#   scripts/check.sh --all --no-web  полная без веб-половины: её целиком делает
#                                    scripts/check-web.sh (гейт выпуска)
#   scripts/check.sh --base REF  сравнивать с REF вместо main
#   scripts/check.sh --fast -E EXPR  свой фильтр тестов nextest вместо выбора по diff (например 'binary(/^it/) & test(/^ws::/)')
# Скрипт для рабочей копии берёт CANTERLOT_TEST_PG_PORT (своя тестовая PostgreSQL, scripts/test-db.sh).
# Прогон встаёт в очередь тяжёлых задач воркера: --all берёт аренду gate (весь станок),
# остальные режимы — build (слот). CANTERLOT_NO_LEASE=1 отключает очередь.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
original_args=("$@")
source ~/.cargo/env

mode=full
all=0
no_web=0
base_ref="${CHECK_BASE:-main}"
custom_filter=""
while (($#)); do
    case "$1" in
        --fast) mode=fast ;;
        --all) all=1 ;;
        --no-web) no_web=1 ;;
        --base) base_ref="${2:?--base требует ссылку}"; shift ;;
        -E) custom_filter="${2:?-E требует выражение}"; shift ;;
        *) echo "Использование: scripts/check.sh [--fast] [--all] [--no-web] [--base REF]" >&2; exit 2 ;;
    esac
    shift
done

# shellcheck disable=SC1091 # путь к scripts/deploy/changed.sh задаётся рабочей копией
source scripts/deploy/changed.sh

lease_kind=build
((all)) && lease_kind=gate
source scripts/lease.sh
lease_self_wrap "$lease_kind" "check.sh${original_args[*]:+ ${original_args[*]}}" \
    bash "$PWD/scripts/check.sh" "${original_args[@]}"
# Гейт исключителен только среди арендованных задач: нагрузка в начале объясняет ложные падения.
printf 'нагрузка: load1 %s на %s ядер, аренда %s\n' "$(cut -d' ' -f1 /proc/loadavg)" "$(nproc)" \
    "${CANTERLOT_LEASE_HELD:-нет}"

# Бюджет аренды делится между линтом и тестовой сборкой, идущими параллельно: каждой по
# половине потоков сборки (CARGO_BUILD_JOBS аренды не больше уже заданного), тестам все.
half_jobs=""
if [[ -n "${CANTERLOT_LEASE_BUDGET:-}" ]]; then
    lease_jobs=${CARGO_BUILD_JOBS:-$CANTERLOT_LEASE_BUDGET}
    half_jobs=$(((lease_jobs + 1) / 2))
fi

started=$SECONDS
stage() { printf '\n==> %s\n' "$1"; stage_started=$SECONDS; }
stage_done() { printf '    %s: %ds\n' "$1" $((SECONDS - stage_started)); }

# .cargo/config.toml задаёт общую базу 55440; переменная окружения её перекрывает.
if [[ -n "${CANTERLOT_TEST_PG_PORT:-}" && -z "${DATABASE_URL:-}" ]]; then
    export DATABASE_URL="postgres://canterlot:canterlot@127.0.0.1:${CANTERLOT_TEST_PG_PORT}/canterlot"
fi

# --- что изменилось относительно main ---
changed=""
unknown=1
if ((!all)) && git rev-parse --verify -q "$base_ref" >/dev/null; then
    merge_base=$(git merge-base HEAD "$base_ref")
    changed=$({ git diff --name-only "$merge_base"; git ls-files --others --exclude-standard; } | sort -u)
    [[ -n "$changed" ]] && unknown=0
fi

want_rust=1
want_web=1
if ((!unknown)); then
    want_rust=0
    want_web=0
    while IFS= read -r path; do
        case "$path" in
            docs/api/* | scripts/* | .config/*) want_rust=1; want_web=1 ;;
            web/*) want_web=1 ;;
            crates/* | Cargo.toml | Cargo.lock | rust-toolchain.toml | .cargo/*) want_rust=1 ;;
            # cli_manifest_matches_docs сверяет закрепление CLI с таблицей в документации.
            cli/* | docs/configuration.md) want_rust=1 ;;
        esac
    done <<<"$changed"
fi
# canterlot-speech собирает transcribe.cpp и грузит ONNX Runtime в рантайме, поэтому
# идёт отдельно от прогонов --all-features. В --fast — только если он менялся.
want_speech=$want_rust
if ((!unknown)) && [[ "$mode" == fast ]]; then
    want_speech=0
    while IFS= read -r path; do
        case "$path" in
            crates/canterlot-speech/* | docker/compose/speech/testdata/* | Cargo.toml | Cargo.lock | rust-toolchain.toml | .cargo/* | .config/* | scripts/check.sh)
                want_speech=1 ;;
        esac
    done <<<"$changed"
fi
# --no-web снимает ровно веб-половину: версия, Rust и canterlot-speech идут как
# обычно. Так гейт выпуска не гоняет веб дважды: полный прогон веба делает
# следующий scripts/check-web.sh.
((no_web)) && want_web=0
printf 'режим: %s, Rust: %s, web: %s, canterlot-speech: %s\n' "$mode" "$((want_rust))" "$((want_web))" "$((want_speech))"

# Быстрый прогон без настоящего Docker не должен молча пропускать проверки
# образов: diff по таким путям в контейнере или на машине без Docker здесь
# отклоняется с направлением на локальную проверку, а не уходит в «skip: ok».
if [[ "$mode" == fast ]] && ((!unknown)) && fast_docker_changed "$merge_base"; then
    docker_ok=1
    if [[ "${CANTERLOT_GATE_CONTAINER:-}" == 1 ]]; then
        docker_ok=0
    elif ! command -v docker >/dev/null 2>&1 || ! docker info >/dev/null 2>&1; then
        docker_ok=0
    fi
    if ((!docker_ok)); then
        printf 'fast: проверки образов в diff требуют настоящего Docker и без него были бы пропущены молча\n' >&2
        printf 'fast: выполните scripts/check.sh --fast --base %s на машине с Docker (локально)\n' "$merge_base" >&2
        exit 1
    fi
fi

# Храповик считает паттерны по правилу и файлу за секунды и не зависит от выбранных путей.
stage "храповик флейковых паттернов"
python3 scripts/flaky-ratchet.py check
python3 scripts/test-flaky-ratchet.py -q
stage_done "храповик флейковых паттернов"

# Адреса resolved в лок-файлах: приватное зеркало не должно уезжать в репозиторий.
stage "реестр в лок-файлах"
python3 scripts/lockfile-registry-check.py
python3 scripts/test-lockfile-registry-check.py -q
stage_done "реестр в лок-файлах"

# Самотест уборки каталогов из /dev/shm работает на своём временном каталоге.
stage "уборка осиротевших тестовых каталогов"
bash scripts/test-reap-stray-tests.sh
stage_done "уборка осиротевших тестовых каталогов"

# Состав гейта сверяется по тексту скриптов за доли секунды, поэтому в каждом режиме.
stage "состав гейта"
bash scripts/gate-coverage.sh
stage_done "состав гейта"

# docs/deploy/compose.md против env.example и ссылок из сообщений программы. Доли секунды,
# поэтому в каждом режиме: якоря называют исходники Rust, а переменные — шаблоны compose.
stage "документация compose"
python3 scripts/compose/check-docs.py
python3 scripts/compose/test-check-docs.py -q
stage_done "документация compose"

if ((all)); then
    stage "версия"
    bash scripts/check-version.sh
    stage_done "версия"
fi

# --- Rust ---
nextest_filter() {
    # Выражение nextest для изменённых крейтов; зависимые от них проверяет полный прогон.
    local expr="" path crate rest name
    declare -A src_changed=() test_bins=() it_modules=() whole_it=()
    while IFS= read -r path; do
        case "$path" in
            crates/*)
                crate=${path#crates/}
                crate=${crate%%/*}
                [[ "$crate" == canterlot-speech ]] && continue
                rest=${path#crates/$crate/}
                if [[ "$rest" =~ ^tests/it/([^/]+)\.rs$ ]]; then
                    # Модуль выбирает свои тесты по имени: бинарник-группу it_<group>
                    # находит binary(/^it/), раскладка групп здесь не нужна.
                    it_modules[$crate]+=" ${BASH_REMATCH[1]}"
                elif [[ "$rest" == tests/it/support/* || "$rest" =~ ^tests/it_[^/]+\.rs$ ]]; then
                    # Поддержка и корень группы объявляют модули всем бинарникам it.
                    whole_it[$crate]=1
                elif [[ "$rest" =~ ^tests/([^/]+)\.rs$ ]]; then
                    test_bins[$crate]+=" ${BASH_REMATCH[1]}"
                else
                    src_changed[$crate]=1
                fi
                ;;
            Cargo.toml | Cargo.lock | rust-toolchain.toml | .cargo/* | docs/api/* | .config/* | scripts/*)
                echo "all"
                return
                ;;
        esac
    done <<<"$changed"
    for crate in "${!src_changed[@]}"; do
        expr+="${expr:+ | }package($crate)"
    done
    for crate in "${!whole_it[@]}"; do
        [[ -n "${src_changed[$crate]:-}" ]] && continue
        expr+="${expr:+ | }(package($crate) & binary(/^it/))"
    done
    for crate in "${!it_modules[@]}"; do
        [[ -n "${src_changed[$crate]:-}" || -n "${whole_it[$crate]:-}" ]] && continue
        for name in ${it_modules[$crate]}; do
            expr+="${expr:+ | }(package($crate) & binary(/^it/) & test(/^${name}::/))"
        done
    done
    for crate in "${!test_bins[@]}"; do
        [[ -n "${src_changed[$crate]:-}" ]] && continue
        for name in ${test_bins[$crate]}; do
            expr+="${expr:+ | }(package($crate) & binary($name))"
        done
    done
    echo "$expr"
}

run_nextest() {
    local profile=default
    local -a filter=()
    if [[ "$mode" == fast ]]; then
        profile=fast
        if ((!unknown)) || [[ -n "$custom_filter" ]]; then
            local expr
            expr=${custom_filter:-$(nextest_filter)}
            if [[ -z "$expr" ]]; then
                echo "тестов для изменённых файлов нет"
                return 0
            fi
            [[ "$expr" != all ]] && filter=(-E "$expr")
            # Выбор по diff может не найти ни одного теста, который nextest запустит: например,
            # изменились только живые тесты под #[ignore]. Это не ошибка. Свой фильтр -E
            # остаётся строгим: пустая выборка там скорее опечатка.
            if [[ -z "$custom_filter" && "$expr" != all ]]; then
                filter+=(--no-tests=warn)
            fi
        fi
    fi
    local status=0
    ${half_jobs:+env CARGO_BUILD_JOBS="$half_jobs"} cargo nextest run --workspace --exclude canterlot-speech \
        --all-features --profile "$profile" --test-threads "${CANTERLOT_TEST_THREADS:-$(nproc)}" "${filter[@]}" || status=$?
    python3 scripts/slowest-tests.py "target/nextest/$profile/junit.xml" 8 || true
    return "$status"
}

run_speech_tests() {
    ((want_speech)) || return 0
    local profile=default
    local -a filter=()
    [[ "$mode" == fast ]] && profile=fast
    [[ -n "$custom_filter" ]] && filter=(-E "$custom_filter" --no-tests=pass)
    ${half_jobs:+env CARGO_BUILD_JOBS="$half_jobs"} cargo nextest run -p canterlot-speech --profile "$profile" \
        --test-threads "${CANTERLOT_TEST_THREADS:-$(nproc)}" "${filter[@]}"
}

lint_rust() {
    # Один clippy с всеми фичами; сборка без фич только проверяется компиляцией,
    # а из её тестов запускается единственный собственный. canterlot-speech —
    # отдельно и без фич (cuda нужна только сборке выпуска).
    cargo clippy --workspace --exclude canterlot-speech --all-targets --all-features -- -D warnings
    if ((want_speech)); then
        cargo clippy -p canterlot-speech --all-targets -- -D warnings
    fi
    [[ "$mode" == fast ]] && return 0
    cargo check --workspace --all-targets
    cargo nextest run -p canterlot-worker --lib -E 'test(synthetic_profiles_are_disabled_without_feature)' --no-tests=fail
}

if ((want_rust)); then
    bash scripts/reap-stray-tests.sh
    if ! cargo nextest --version >/dev/null 2>&1; then
        bash scripts/install-tools.sh
    fi
    if ! (exec 3<>"/dev/tcp/127.0.0.1/${CANTERLOT_TEST_PG_PORT:-55440}") 2>/dev/null; then
        stage "тестовая PostgreSQL"
        bash scripts/test-db.sh up
        stage_done "база"
    fi
    stage "fmt"
    cargo fmt --all --check
    stage_done fmt

    # Линт идёт в отдельном каталоге сборки одновременно с тестовой сборкой.
    # Инкрементальный кэш clippy почти не экономит, а <target>/lint растёт на
    # десятки гигабайт за день (57 ГБ за сутки), поэтому у линта он выключен.
    # Тестовая сборка ниже сохраняет обычное поведение. Внешний CARGO_TARGET_DIR
    # (у сессий он на другом томе) переносится и на линт: иначе в рабочей копии
    # появляется брошенный target/lint.
    stage "линт и тесты (параллельно)"
    lint_log=$(mktemp)
    (
        export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}/lint"
        export CARGO_INCREMENTAL=0
        [[ -n "$half_jobs" ]] && export CARGO_BUILD_JOBS="$half_jobs"
        lint_rust
    ) >"$lint_log" 2>&1 &
    lint_pid=$!
    run_status=0
    run_nextest || run_status=$?
    run_speech_tests || run_status=$?
    lint_status=0
    wait "$lint_pid" || lint_status=$?
    # `cargo::unused_dependencies` — линт cargo, а не rustc: `-D warnings` его не
    # поднимает. В обычной сборке он только предупреждает, а проверка делает его
    # ошибкой, чтобы неиспользуемая зависимость не копилась незамеченной.
    if grep -q '^warning: unused dependenc' "$lint_log"; then
        echo "--- неиспользуемые зависимости ---"
        grep -A3 '^warning: unused dependenc' "$lint_log"
        lint_status=1
    fi
    if ((lint_status)); then
        echo "--- линт упал ---"
        tail -n 80 "$lint_log"
    fi
    rm -f "$lint_log"
    stage_done "линт и тесты"
    # В любом режиме и при любом исходе: у исполнителей идёт только --fast, часто с падениями,
    # а старые копии тестовых бинарников копятся по гигабайту за пересборку.
    bash scripts/prune-target.sh || true
    ((run_status == 0 && lint_status == 0)) || exit 1
    # После гейта инкрементальный кэш своей рабочей копии не нужен: при тех же исходниках
    # его удаление ничего не пересобирает, а копится он на десятки гигабайт. Сборка тестов
    # с CARGO_INCREMENTAL=0 вместо этого держала бы вторую копию тестовых бинарников, и
    # prune-target.sh заставлял бы следующий --fast их перелинковать (замер 2026-11-08).
    if ((all)) && [[ -d target/debug/incremental && ! -L target/debug/incremental ]]; then
        rm -rf -- "$PWD/target/debug/incremental"
        echo "удалён target/debug/incremental"
    fi
fi

# --- web ---
if ((want_web)); then
    stage "web"
    if [[ "$mode" == fast ]]; then
        bash scripts/check-web.sh --fast ${merge_base:+--base "$merge_base"}
    else
        bash scripts/check-web.sh
    fi
    stage_done web
fi

# --- deploy ---
# Наборы обвязки идут долго (~10 минут) и содержат тайминги, поэтому в --fast —
# только когда diff их затронул; в гейте это отдельный шаг scripts/gate.sh.
if [[ "$mode" == fast ]] && ((!all)); then
    if deploy_tests_needed fast "${merge_base:-}"; then
        stage "deploy tests"
        bash scripts/deploy/tests/run.sh
        stage_done "deploy tests"
    else
        printf 'deploy: skipped (no deploy changes)\n'
    fi
fi

# --- гейт ---
# scripts/gate/test.sh (около 20 с, без сети и docker) — когда diff затронул scripts/gate*:
# scripts/gate.sh, gate-coverage.sh, gate-remote.sh или каталог scripts/gate/, — или
# scripts/deploy/traps.sh, который подключает runner-gate.sh; при неизвестном diff — всегда.
# В --all его нет: сам гейт его не гоняет, правку гейта проверяет check.sh автора.
if ((!all)); then
    want_gate=$unknown
    while IFS= read -r path; do
        case "$path" in scripts/gate* | scripts/deploy/traps.sh) want_gate=1 ;; esac
    done <<<"$changed"
    if ((want_gate)); then
        stage "gate tests"
        bash scripts/gate/test.sh
        stage_done "gate tests"
    else
        printf 'gate tests: skipped (no scripts/gate* or scripts/deploy/traps.sh changes)\n'
    fi
fi

# --- однострочная установка ---
# Тест install.sh поднимает локальный HTTP-сервер и ничего не ставит на хост.
want_install=$unknown
((all)) && want_install=1
while IFS= read -r path; do
    case "$path" in scripts/install.sh | scripts/test-install-sh.sh) want_install=1 ;; esac
done <<<"$changed"
if ((want_install)); then
    stage "install.sh"
    bash scripts/test-install-sh.sh
    stage_done "install.sh"
else
    printf 'install.sh: skipped (no changes)\n'
fi

# --- образ web ---
# Тест точки входа подставляет caddy и не требует docker: ~секунда. Тест с настоящим
# Caddy (~10 с) сам пропускается там, где docker нет, например в контейнере гейта.
want_web_image=$unknown
((all)) && want_web_image=1
while IFS= read -r path; do
    case "$path" in
        docker/compose/web/* | crates/canterlot-ctl/src/render.rs | \
            crates/canterlot-ctl/tests/golden/*)
            want_web_image=1
            ;;
    esac
done <<<"$changed"
if ((want_web_image)); then
    stage "web image"
    bash docker/compose/web/test-entrypoint.sh
    bash docker/compose/web/test-caddy.sh
    stage_done "web image"
else
    printf 'web image: skipped (no changes)\n'
fi

# --- образ speech и образ модели ---
# Тесты точки входа и копирования пакета подставляют службу и docker: ~секунда.
want_speech_image=$unknown
((all)) && want_speech_image=1
while IFS= read -r path; do
    case "$path" in
        docker/compose/speech/* | scripts/speech/publish-model-image.sh)
            want_speech_image=1
            ;;
    esac
done <<<"$changed"
if ((want_speech_image)); then
    stage "speech image"
    bash docker/compose/speech/test-entrypoint.sh
    bash docker/compose/speech/test-model-image.sh
    stage_done "speech image"
else
    printf 'speech image: skipped (no changes)\n'
fi

# --- образы compose-установки ---
# hadolint по Dockerfile, рендер compose-файлов с `docker compose config`, список случаев
# сквозной проверки (scripts/compose-e2e) и самотест скана
# слоёв (сборка образов FROM scratch, если есть docker). Без docker и compose тесты
# говорят, что пропустили; hadolint ставится закреплённой версией.
want_compose_images=$unknown
((all)) && want_compose_images=1
while IFS= read -r path; do
    case "$path" in
        docker/compose/* | scripts/compose/* | scripts/compose-e2e/* | cli/* | scripts/install-tools.sh) want_compose_images=1 ;;
    esac
done <<<"$changed"
if ((want_compose_images)); then
    stage "образы compose"
    hadolint_bin=$(bash scripts/install-tools.sh hadolint)
    "$hadolint_bin" --config docker/compose/.hadolint.yaml docker/compose/*/Dockerfile \
        docker/compose/speech/model-image/Dockerfile
    bash scripts/compose/test-render.sh
    python3 scripts/compose/test-scan-layers.py -q
    bash scripts/compose-e2e/test-list.sh
    stage_done "образы compose"
else
    printf 'compose images: skipped (no changes)\n'
fi

bash scripts/list-quarantine.sh
printf '\nготово за %ds\n' $((SECONDS - started))
