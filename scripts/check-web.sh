#!/usr/bin/env bash
# Проверка веба.
#   scripts/check-web.sh                 сверка геометрии значков Lucide, сгенерированных типов API,
#                                        svelte-check, eslint, токены, vitest, проверки сборки и прокрутка в Chromium;
#   scripts/check-web.sh --fast          то же, vitest только по изменённым файлам;
#                                        проверки собранных артефактов — только если была сборка;
#   scripts/check-web.sh --fast --base REF  сравнивать с REF (по умолчанию main)
#   scripts/check-web.sh --stack         аргумент принимается, но ничего не меняет.
# Прогон встаёт в очередь тяжёлых задач воркера: build.
set -euo pipefail

cd "$(dirname "$0")/../web"
original_args=("$@")

fast=0
stack=0
built=0
base=main
while (($#)); do
    case "$1" in
        --fast) fast=1 ;;
        --stack) stack=1 ;;
        --base) base="${2:?--base требует ссылку}"; shift ;;
        *) echo 'Использование: bash scripts/check-web.sh [--fast] [--base REF] [--stack]' >&2; exit 2 ;;
    esac
    shift
done
if ((stack)); then
    echo 'check-web.sh: --stack не меняет состав проверок' >&2
fi
# shellcheck source=scripts/lease.sh
source ../scripts/lease.sh
lease_self_wrap build "check-web.sh${original_args[*]:+ ${original_args[*]}}" \
    bash "$(cd .. && pwd)/scripts/check-web.sh" "${original_args[@]}"

# Lock-файл ставится и вне локальной сети: в нём только публичный реестр npm.
[[ -f package-lock.json ]] || { echo 'BLOCKED: нет web/package-lock.json' >&2; exit 1; }
foreign=$(grep -oE '"resolved": "[^"]+' package-lock.json | grep -vc '"resolved": "https://registry.npmjs.org/' || true)
if ((foreign)); then
    echo "BLOCKED: в web/package-lock.json $foreign ссылок не на https://registry.npmjs.org/;" \
        "заменить адрес реестра в полях resolved" >&2
    exit 1
fi

if [[ $(df --output=avail -BG / | tail -1 | tr -dc '0-9') -lt 5 ]]; then
    echo 'BLOCKED: менее 5 ГБ свободного места' >&2
    exit 1
fi
export TOKIO_WORKER_THREADS="${TOKIO_WORKER_THREADS:-4}"
export RAYON_NUM_THREADS="${RAYON_NUM_THREADS:-4}"
export MOZ_TASKCONTROLLER_THREADCOUNT="${MOZ_TASKCONTROLLER_THREADCOUNT:-4}"
export GSETTINGS_BACKEND="${GSETTINGS_BACKEND:-memory}"

started=$SECONDS
logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT
declare -a pids=() names=()
background() {
    local name=$1
    shift
    "$@" >"$logs/$name.log" 2>&1 &
    pids+=($!)
    names+=("$name")
}
join_background() {
    local failed=0 index
    for index in "${!pids[@]}"; do
        if wait "${pids[$index]}"; then
            printf '    %s: ok\n' "${names[$index]}"
        else
            printf -- '--- %s упал ---\n' "${names[$index]}"
            tail -n 60 "$logs/${names[$index]}.log"
            failed=1
        fi
    done
    pids=()
    names=()
    return "$failed"
}

# Зависимости ставятся только когда lock-файл новее установленного.
if [[ ! -d node_modules || package-lock.json -nt node_modules/.package-lock.json ]]; then
    npm ci
fi
npx --no-install svelte-kit sync

# Реестр значков сверяется с закреплёнными исходниками Lucide без сети: путь, поправленный
# руками, или значок без сопоставления валят проверку.
printf '\n==> значки Lucide\n'
node scripts/lucide-icon.mjs --check

# Сгенерированные типы сверяются с docs/api: в быстром режиме, только когда менялся контракт или сами типы.
api_changed=1
if ((fast)) && api_base=$(git merge-base HEAD "$base" 2>/dev/null); then
    api_changed=$({ git diff --name-only "$api_base" -- ../docs/api src/lib/api/generated scripts/gen-api.mjs; git ls-files --others --exclude-standard -- ../docs/api src/lib/api/generated; } | grep -c . || true)
fi
if ((api_changed)); then
    printf '\n==> сгенерированные типы API\n'
    node scripts/gen-api.mjs --check
fi

unit=(npx --no-install vitest run)
if ((fast)) && merge_base=$(git merge-base HEAD "$base" 2>/dev/null); then
    unit=(npx --no-install vitest run --changed "$merge_base" --passWithNoTests)
fi

printf '\n==> статические проверки и vitest\n'
background check npm run check
background lint npm run lint
background tokens npm run lint:tokens
background unit "${unit[@]}"

if ((!fast)); then
    build_version="gate-${logs##*/}"
    PWA_BUILD_DIR=build PWA_VERSION="$build_version" VITE_UI_TESTS=1 npm run build
    built=1
fi
join_background

# Проверки, читающие build/, идут только после сборок: иначе сборка удаляет
# каталог под работающим vitest и тесты падают с ENOENT.
if ((built)); then
    printf '\n==> проверки собранных артефактов\n'
    npx --no-install vitest run --config vitest.build.config.ts
    printf '\n==> прокрутка в Chromium (FakeHub)\n'
    python3 -I ../scripts/gate/scroll.py "$build_version" "$logs"
else
    printf '\n==> проверки собранных артефактов пропущены: сборка не запускалась\n'
fi

export PATH="${HOME}/.cargo/bin:${PATH}"
printf 'web готов за %ds\n' $((SECONDS - started))
