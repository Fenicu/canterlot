#!/usr/bin/env bash
# Ставит инструменты проверок готовыми бинарниками.
#
#   scripts/install-tools.sh            cargo-nextest в ~/.cargo/bin (сборка из исходников занимает минуты)
#   scripts/install-tools.sh hadolint   hadolint закреплённой версии; печатает путь к бинарнику
set -euo pipefail

hadolint_version=2.15.1
hadolint_sha256=c7187db94eeeeca956519a6af171adc31453941a1e777961f6e680f697c8c507

install_nextest() {
    if cargo nextest --version >/dev/null 2>&1; then
        return 0
    fi
    case "$(uname -sm)" in
        "Linux x86_64") target=linux ;;
        "Linux aarch64") target=linux-arm ;;
        *) echo "Нет готового cargo-nextest для $(uname -sm): cargo install --locked cargo-nextest" >&2; exit 1 ;;
    esac
    mkdir -p "$HOME/.cargo/bin"
    curl -fsSL "https://get.nexte.st/latest/$target" | tar zxf - -C "$HOME/.cargo/bin"
    cargo nextest --version
}

# Бинарник лежит в каталоге с версией: смена версии не подхватит старый файл, а
# проверка суммы идёт до того, как файл получит своё имя.
install_hadolint() {
    local dir bin tmp
    if command -v hadolint >/dev/null 2>&1 \
        && [[ "$(hadolint --version 2>/dev/null)" == *" $hadolint_version"* ]]; then
        command -v hadolint
        return 0
    fi
    [[ "$(uname -sm)" == "Linux x86_64" ]] || { echo "Нет закреплённого hadolint для $(uname -sm)" >&2; exit 1; }
    dir=${CANTERLOT_TOOLS_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/canterlot-tools}/hadolint-$hadolint_version
    bin=$dir/hadolint
    # Уже лежащий в кэше бинарник переиспользуется только после сверки с
    # закреплённой суммой: плохой записи нельзя дать ни выполниться, ни
    # молча замениться загрузкой — проверка обязана упасть с причиной.
    if [[ -L "$bin" ]]; then
        echo "hadolint: кэшированный файл является ссылкой: $bin" >&2
        exit 1
    fi
    if [[ -e "$bin" ]]; then
        if [[ ! -f "$bin" || ! -x "$bin" ]]; then
            echo "hadolint: кэшированный файл не является обычным исполняемым файлом: $bin" >&2
            exit 1
        fi
        if ! echo "$hadolint_sha256  $bin" | sha256sum -c --quiet - >&2; then
            echo "hadolint: сумма кэшированного файла не сходится: $bin" >&2
            exit 1
        fi
        printf '%s\n' "$bin"
        return 0
    fi
    mkdir -p "$dir"
    tmp=$(mktemp "$dir/.download.XXXXXX")
    curl -fsSL -o "$tmp" \
        "https://github.com/hadolint/hadolint/releases/download/v$hadolint_version/hadolint-linux-x86_64" \
        || { rm -f -- "$tmp"; echo "hadolint: загрузка не удалась" >&2; exit 1; }
    if ! echo "$hadolint_sha256  $tmp" | sha256sum -c --quiet - >&2; then
        rm -f -- "$tmp"
        echo "hadolint: сумма не сходится" >&2
        exit 1
    fi
    chmod 0755 "$tmp"
    mv "$tmp" "$bin"
    printf '%s\n' "$bin"
}

case "${1:-nextest}" in
    nextest) install_nextest ;;
    hadolint) install_hadolint ;;
    *) echo "Использование: scripts/install-tools.sh [nextest|hadolint]" >&2; exit 2 ;;
esac
