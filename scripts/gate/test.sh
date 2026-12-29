#!/usr/bin/env bash
# Быстрые проверки аргументов и предусловий scripts/gate.sh,
# scripts/gate-remote.sh и scripts/gate/in-container.sh: без сети, без docker
# и без прогона гейта. Полный прогон проверяет scripts/gate-remote.sh --local.
set -euo pipefail
export LC_ALL=C

cd "$(dirname "${BASH_SOURCE[0]}")/../.."

# Окружение внешнего контейнерного прогона не должно протекать во вложенные
# фикстуры: этот сьют гоняет локальный гейт под подменами, и утекшая метка
# контейнера (CANTERLOT_GATE_CONTAINER) или аренды подавила бы шаги, которые
# случай ожидает включёнными (например, сборку выпуска за fake docker), а
# утекшая CANTERLOT_NO_LEASE — проверки классификации аренды. Утекший
# CANTERLOT_GATE_TMPDIR (контейнер ставит его в /tmp намеренно) заменил бы
# выбор каталога в памяти, который проверяет отдельный случай ниже. Метки и
# значения ставит только явное окружение конкретного случая ниже.
unset CANTERLOT_GATE_CONTAINER CANTERLOT_FAST_CONTAINER CANTERLOT_NO_LEASE \
    CANTERLOT_LEASE_HELD CANTERLOT_LEASE_BUDGET CANTERLOT_GATE_TMPDIR CANTERLOT_TOOLS_CACHE

gate=scripts/gate-remote.sh
# Литеральный путь: тест удаляет только свой каталог и только с меткой.
tmp=/tmp/canterlot-gate-test
if [[ -e "$tmp" ]]; then
    [[ -f "$tmp/.canterlot-gate-test" ]] || {
        echo "FATAL: $tmp занят не этим тестом" >&2
        exit 1
    }
    rm -rf /tmp/canterlot-gate-test
fi
mkdir -p /tmp/canterlot-gate-test
: >/tmp/canterlot-gate-test/.canterlot-gate-test
trap 'rm -rf /tmp/canterlot-gate-test' EXIT

# --runner prefer — значение по умолчанию: без фикстуры конфига раннеров нет, гейт
# идёт локально. Тесты не должны читать настоящий конфиг воркера владельца.
export CANTERLOT_WORKER_CONFIG="$tmp/worker.toml"
# Локальный гейт кладёт TMPDIR в каталог под /dev/shm; в тестах корень — свой каталог,
# чтобы ни один прогон не писал в настоящий /dev/shm.
shm="$tmp/shm"
mkdir -p "$shm"
export CANTERLOT_GATE_SHM="$shm"
# Настоящая сборка выпуска в тестах не идёт: по умолчанию шаг считается ненужным, а отдельные
# проверки ниже включают его вместе с подменой команды.
export CANTERLOT_GATE_RELEASE_BUILD_NEEDED=0

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
out="$tmp/log"
run() {
    local want=$1
    shift
    local got=0
    "$@" >"$out" 2>&1 || got=$?
    [[ "$got" == "$want" ]] || { cat "$out" >&2; fail "ожидался код $want, получен $got: $*"; }
}

run 2 bash "$gate" --bogus
grep -q 'Использование' "$out" || fail "нет подсказки при неизвестном аргументе"
run 0 bash "$gate" --help
grep -q 'Использование' "$out" || fail "--help не печатает подсказку"

run 1 bash "$gate" nosuchrev --local
grep -q 'нет такого коммита' "$out" || { cat "$out" >&2; fail "нет отказа для отсутствующего коммита"; }

sha12=$(git rev-parse --short=12 HEAD)

# Существующий каталог результата отказывается до обращения к docker: CANTERLOT_DOCKER
# заведомо несуществующий, и сообщение должно быть именно про каталог.
mkdir -p "$tmp/out/$sha12"
: >"$tmp/out/$sha12/marker"
run 1 env CANTERLOT_GATE_OUT="$tmp/out" CANTERLOT_DOCKER=/nonexistent/canterlot-docker \
    bash "$gate" HEAD --local
grep -q 'уже существует' "$out" || { cat "$out" >&2; fail "нет отказа для существующего каталога"; }

# --local без docker: пустой каталог результата, docker подменён на несуществующий путь.
mkdir -p "$tmp/out-empty"
run 1 env CANTERLOT_GATE_OUT="$tmp/out-empty" CANTERLOT_DOCKER=/nonexistent/canterlot-docker \
    bash "$gate" HEAD --local
grep -q 'нет docker' "$out" || { cat "$out" >&2; fail "нет отказа без docker"; }

# Аргументы in-container.sh проверяются до базы, npm и docker.
mkdir -p "$tmp/src" "$tmp/outdir" "$tmp/full-out"
: >"$tmp/full-out/marker"
run 2 bash scripts/gate/in-container.sh
run 1 bash scripts/gate/in-container.sh --src "$tmp/src" --out "$tmp/outdir" --sha not-a-sha
grep -q 'не sha12' "$out" || { cat "$out" >&2; fail "нет отказа для неверного --sha"; }
run 1 bash scripts/gate/in-container.sh --src "$tmp/missing" --out "$tmp/outdir" \
    --sha "$sha12"
grep -q 'нет каталога исходников' "$out" || { cat "$out" >&2; fail "нет отказа без --src"; }
run 1 bash scripts/gate/in-container.sh --src "$tmp/src" --out "$tmp/full-out" \
    --sha "$sha12"
grep -q 'не пуст' "$out" || { cat "$out" >&2; fail "нет отказа для непустого --out"; }

# in-container.sh не чистит /tmp: свой пустой каталог на прогон монтируют gate-remote.sh и
# runner-gate.sh. Чистка общего /tmp снесла бы файлы выката и сессий машины, поэтому её нет и
# в тексте. Поведение проверяется только в отдельном пространстве монтирования с tmpfs поверх
# /tmp, чтобы регрессия не тронула настоящий /tmp: без метки, на чужом HEAD и с непустым /tmp —
# отказ, и файл в /tmp остаётся.
if grep -nE '(find|rm)[^#]*/tmp' scripts/gate/in-container.sh | grep -v '^[0-9]*:#'; then
    fail 'in-container.sh снова чистит /tmp'
fi
if unshare -rm true 2>/dev/null; then
    # shellcheck disable=SC2016 # раскрывается во внутреннем bash
    in_ns='
set -u
mount -t tmpfs tmpfs /tmp || { echo NS_FAILED; exit 0; }
mkdir /tmp/out
: >/tmp/sentinel
rc=0
bash scripts/gate/in-container.sh --src "$PWD" --out /tmp/out --sha "$1" || rc=$?
echo "RC=$rc"
[ -e /tmp/sentinel ] && echo SENTINEL_KEPT
exit 0
'
    run 0 env -u CANTERLOT_GATE_CONTAINER unshare -rm bash -c "$in_ns" ns "$sha12"
    if ! grep -q NS_FAILED "$out"; then
        grep -q 'не в контейнере' "$out" || { cat "$out" >&2; fail 'in-container.sh вне контейнера не отказал'; }
        grep -qx 'RC=1' "$out" || { cat "$out" >&2; fail 'in-container.sh вне контейнера: код не 1'; }
        grep -qx SENTINEL_KEPT "$out" || { cat "$out" >&2; fail 'in-container.sh вне контейнера вычистил /tmp'; }
        # Метка есть, но HEAD рабочей копии не тот, что назван: отказ тоже до чистки.
        run 0 env CANTERLOT_GATE_CONTAINER=1 unshare -rm bash -c "$in_ns" ns 000000000000
        grep -q 'HEAD в .* не 000000000000' "$out" || { cat "$out" >&2; fail 'in-container.sh не отказал на чужом HEAD'; }
        grep -qx SENTINEL_KEPT "$out" || { cat "$out" >&2; fail 'in-container.sh на чужом HEAD вычистил /tmp до сверки'; }
        # Метка и HEAD верны, но /tmp не пуст (чужой каталог): отказ, ничего не удалено.
        run 0 env CANTERLOT_GATE_CONTAINER=1 unshare -rm bash -c "$in_ns" ns "$sha12"
        grep -q '/tmp не пуст' "$out" || { cat "$out" >&2; fail 'in-container.sh не отказал на непустом /tmp'; }
        grep -qx SENTINEL_KEPT "$out" || { cat "$out" >&2; fail 'in-container.sh вычистил непустой /tmp'; }
    fi
else
    printf 'пропуск: unshare -rm недоступен, /tmp проверен только по тексту\n'
fi

# --- кэш инструментов гейта: смонтированный CARGO_HOME и hadolint из кэша ---
# HOME контейнера гейта эфемерен, а готовый hadolint лежит в смонтированном
# кэше раннера (оба прогона — runner-gate.sh и runner-fast.sh — монтируют его
# в /cache/cargo и ставят CARGO_HOME=/cache/cargo; это проверяется ниже по
# журналу fake docker). in-container.sh при таком CARGO_HOME обязан экспортировать
# CANTERLOT_TOOLS_CACHE=/cache/cargo/canterlot-tools, чтобы scripts/check.sh нашёл
# бинарник в кэше, а не качал заново; явное значение не перезаписывается, а
# произвольный CARGO_HOME не превращается в /cache/cargo.
# Сама логика выбора каталога вынесена в export_gate_tools_cache в
# scripts/gate/in-container.sh: тест вырезает её оттуда и гоняет синтетические
# случаи в своём каталоге сьюты, без namespace и общих каталогов хоста.
tools_fx="$tmp/tools-cache-fixture"
mkdir -p "$tools_fx"
real_bash=$(command -v bash)
tools_logic="$tools_fx/env-logic.sh"
sed -n '/^export_gate_tools_cache() {/,/^}/p' scripts/gate/in-container.sh >"$tools_logic"
[[ -s "$tools_logic" ]] || fail 'не нашлась export_gate_tools_cache в in-container.sh'
# shellcheck disable=SC2016 # раскрывается во внутреннем bash -c
tools_inner='source "$1"; export_gate_tools_cache; printf "%s\n" "${CANTERLOT_TOOLS_CACHE:-__unset__}"'
tools_env_case() {
    local desc=$1 cargo_home=$2 tools_cache=$3 want=$4 got
    if [[ "$tools_cache" == __unset__ ]]; then
        got=$(env -u CANTERLOT_TOOLS_CACHE CARGO_HOME="$cargo_home" "$real_bash" -c \
            "$tools_inner" _ "$tools_logic")
    else
        got=$(CANTERLOT_TOOLS_CACHE="$tools_cache" CARGO_HOME="$cargo_home" "$real_bash" -c \
            "$tools_inner" _ "$tools_logic")
    fi
    [[ "$got" == "$want" ]] || fail "$desc: CANTERLOT_TOOLS_CACHE=$got, ожидался $want"
}
tools_env_case mounted /cache/cargo __unset__ /cache/cargo/canterlot-tools
tools_env_case explicit /cache/cargo /explicit/tools /explicit/tools
tools_env_case empty-explicit /cache/cargo "" /cache/cargo/canterlot-tools
tools_env_case arbitrary /arbitrary/cargo __unset__ __unset__

# scripts/install-tools.sh hadolint: готовый кэшированный бинарник повторно
# используется без сети, но только после сверки с закреплённой суммой;
# плохой, ссылочный, каталог и неисполняемый записи останавливают проверку
# и не перезаписываются, а холодный кэш качает и сверяет как раньше.
# Сеть офлайн недоступна, поэтому curl подменён в приватной фикстуре и пишет
# маркерный контент; сумма настоящая: фикстура — копия install-tools.sh с
# закреплённой суммой этого маркерного файла, sha256sum в PATH фикстуры
# настоящий. PATH фикстуры без системного hadolint, чтобы ранний путь по
# PATH не обошёл кэш.
toolbin="$tools_fx/bin"
mkdir -p "$toolbin" "$tools_fx/home"
for cmd in bash chmod mkdir mktemp mv rm sha256sum; do
    ln -s "$(command -v "$cmd")" "$toolbin/$cmd"
done
cat >"$toolbin/uname" <<'EOS'
#!/usr/bin/env bash
printf 'Linux x86_64\n'
EOS
cat >"$toolbin/curl" <<'EOS'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${FAKE_CURL_LOG:?}"
out="" prev=""
for arg in "$@"; do
    [[ "$prev" == -o ]] && out=$arg
    prev=$arg
done
[[ -n "$out" ]] || exit 9
if [[ "${FAKE_CURL_CONTENT:-good}" == good ]]; then
    printf 'good-fake-hadolint\n' >"$out"
else
    printf 'bad-fake-hadolint\n' >"$out"
fi
EOS
chmod +x "$toolbin/uname" "$toolbin/curl"
tools_ver=$(sed -n 's/^hadolint_version=//p' scripts/install-tools.sh)
[[ -n "$tools_ver" ]] || fail 'не нашлась версия hadolint в install-tools.sh'
# Изолированная копия скрипта с закреплённой суммой маркерного «хорошего»
# файла: sha256sum в фикстуре настоящий, поэтому сверка идёт по-настоящему,
# а сеть не нужна.
printf 'good-fake-hadolint\n' >"$tools_fx/good-content"
good_sha=$(sha256sum "$tools_fx/good-content" | cut -d' ' -f1)
tools_script="$tools_fx/install-tools.sh"
cp scripts/install-tools.sh "$tools_script"
sed -i "s/^hadolint_sha256=.*/hadolint_sha256=$good_sha/" "$tools_script"
grep -qx "hadolint_sha256=$good_sha" "$tools_script" \
    || fail 'не удалось поставить фикстуре известную сумму hadolint'
curl_log="$tools_fx/curl.log"
run_hadolint() {
    local want=$1 cache=$2 content=${3:-good}
    run "$want" env -u XDG_CACHE_HOME PATH="$toolbin" HOME="$tools_fx/home" \
        FAKE_CURL_LOG="$curl_log" FAKE_CURL_CONTENT="$content" \
        CANTERLOT_TOOLS_CACHE="$cache" "$real_bash" "$tools_script" hadolint
}
tools_bin() { printf '%s/hadolint-%s/hadolint' "$1" "$tools_ver"; }

# Готовый хороший бинарник в кэше: путь без загрузки.
cache_good="$tools_fx/cache-good"
mkdir -p "$(dirname "$(tools_bin "$cache_good")")"
printf 'good-fake-hadolint\n' >"$(tools_bin "$cache_good")"
chmod 0755 "$(tools_bin "$cache_good")"
: >"$curl_log"
run_hadolint 0 "$cache_good"
[[ $(cat "$out") == "$(tools_bin "$cache_good")" ]] \
    || { cat "$out" >&2; fail 'готовый hadolint из кэша не возвращён по пути из кэша'; }
[[ ! -s "$curl_log" ]] || fail 'curl вызван при готовом hadolint в кэше'

# Несходящаяся сумма: отказ до возврата пути, без выполнения, удаления и перезаписи.
cache_bad="$tools_fx/cache-bad"
mkdir -p "$(dirname "$(tools_bin "$cache_bad")")"
cat >"$(tools_bin "$cache_bad")" <<EOF
#!/bin/sh
printf 'executed\n' >"$tools_fx/executed-bad"
EOF
chmod 0755 "$(tools_bin "$cache_bad")"
cp "$(tools_bin "$cache_bad")" "$tools_fx/bad.before"
: >"$curl_log"
run_hadolint 1 "$cache_bad"
grep -q 'сумма кэшированного' "$out" || { cat "$out" >&2; fail 'нет отказа по сумме кэшированного hadolint'; }
cmp "$(tools_bin "$cache_bad")" "$tools_fx/bad.before" \
    || fail 'плохая кэшированная запись перезаписана или удалена'
[[ ! -s "$curl_log" ]] || fail 'curl вызван при плохой кэшированной записи'
[[ ! -e "$tools_fx/executed-bad" ]] || fail 'плохой кэшированный бинарник выполнен'

# Ссылка вместо обычного файла: отказ, ссылка не заменяется.
cache_link="$tools_fx/cache-link"
mkdir -p "$(dirname "$(tools_bin "$cache_link")")"
cat >"$tools_fx/link-target" <<EOF
#!/bin/sh
# good-fake-hadolint
printf 'executed\n' >"$tools_fx/executed-link"
EOF
chmod 0755 "$tools_fx/link-target"
ln -s "$tools_fx/link-target" "$(tools_bin "$cache_link")"
: >"$curl_log"
run_hadolint 1 "$cache_link"
grep -q 'ссылк' "$out" || { cat "$out" >&2; fail 'нет отказа для ссылки вместо hadolint в кэше'; }
[[ -L "$(tools_bin "$cache_link")" ]] || fail 'ссылка в кэше заменена обычным файлом'
[[ ! -s "$curl_log" ]] || fail 'curl вызван при ссылке в кэше'
[[ ! -e "$tools_fx/executed-link" ]] || fail 'бинарник по ссылке из кэша выполнен'

# Каталог и неисполняемый обычный файл — тоже отказ без загрузки.
cache_dir="$tools_fx/cache-dir"
mkdir -p "$(tools_bin "$cache_dir")"
: >"$curl_log"
run_hadolint 1 "$cache_dir"
grep -q 'обычным исполняемым' "$out" || { cat "$out" >&2; fail 'нет отказа для каталога вместо hadolint в кэше'; }
[[ -d "$(tools_bin "$cache_dir")" ]] || fail 'каталог в кэше перезаписан'
[[ ! -s "$curl_log" ]] || fail 'curl вызван при каталоге в кэше'
cache_noexec="$tools_fx/cache-noexec"
mkdir -p "$(dirname "$(tools_bin "$cache_noexec")")"
printf 'good-fake-hadolint\n' >"$(tools_bin "$cache_noexec")"
chmod 0644 "$(tools_bin "$cache_noexec")"
: >"$curl_log"
run_hadolint 1 "$cache_noexec"
grep -q 'обычным исполняемым' "$out" || { cat "$out" >&2; fail 'нет отказа для неисполняемого hadolint в кэше'; }
[[ ! -s "$curl_log" ]] || fail 'curl вызван при неисполняемом hadolint в кэше'

# Холодный кэш: скачивание, сверка суммы перед установкой и повторное
# использование уже скачанного без второй загрузки.
cache_cold="$tools_fx/cache-cold"
: >"$curl_log"
run_hadolint 0 "$cache_cold" good
[[ $(cat "$out") == "$(tools_bin "$cache_cold")" ]] \
    || { cat "$out" >&2; fail 'холодный кэш не дал путь к скачанному hadolint'; }
[[ -x "$(tools_bin "$cache_cold")" ]] || fail 'скачанный hadolint не исполняемый'
grep -q 'good-fake-hadolint' "$(tools_bin "$cache_cold")" || fail 'скачанный hadolint не тот файл'
[[ -s "$curl_log" ]] || fail 'холодный кэш не вызвал загрузку'
: >"$curl_log"
run_hadolint 0 "$cache_cold" good
[[ ! -s "$curl_log" ]] || fail 'скачанный hadolint при повторном запуске снова качался'

# Холодный кэш с плохой загрузкой: сумма не сходится, файл не устанавливается.
cache_coldbad="$tools_fx/cache-cold-bad"
: >"$curl_log"
run_hadolint 1 "$cache_coldbad" bad
grep -q 'сумма не сходится' "$out" || { cat "$out" >&2; fail 'холодный кэш принял плохую загрузку'; }
[[ ! -e "$(tools_bin "$cache_coldbad")" ]] || fail 'плохая загрузка установлена в кэш'
[[ -s "$curl_log" ]] || fail 'холодный кэш не вызвал загрузку при плохой сумме'

# --- scripts/gate.sh: отказы и аренда без прогона проверок ---
# Гейт проверяет чистоту копии до аренды, а аренду — до npm ci: это проверяется
# в пустом репозитории, без единого реального шага.
scratch="$tmp/scratch"
mkdir -p "$scratch/scripts/gate"
cp scripts/gate/scroll-cases.txt "$scratch/scripts/gate/"
cp scripts/gate.sh scripts/lease.sh "$scratch/scripts/"
chmod 0755 "$scratch/scripts/gate.sh"
(
    cd "$scratch"
    git init -q
    git config user.email gate@example.invalid
    git config user.name gate
    git config commit.gpgsign false
    : >tracked
    git add tracked scripts
    git commit -qm init
)
: >"$scratch/dirty"
run 1 env CANTERLOT_LEASE_DRY=1 bash "$scratch/scripts/gate.sh"
grep -q -- '--no-attest' "$out" || { cat "$out" >&2; fail 'грязная копия: нет подсказки --no-attest'; }
[[ ! -e "$scratch/.superpowers" ]] || fail 'грязная копия успела создать .superpowers'
run 0 env CANTERLOT_LEASE_DRY=1 bash "$scratch/scripts/gate.sh" --no-attest
grep -q 'kind=gate' "$out" || { cat "$out" >&2; fail '--no-attest не дошёл до аренды'; }
rm -f "$scratch/dirty"
run 0 env CANTERLOT_LEASE_DRY=1 bash "$scratch/scripts/gate.sh"
grep -q 'kind=gate' "$out" || { cat "$out" >&2; fail 'чистая копия не дошла до аренды'; }
run 2 bash "$scratch/scripts/gate.sh" --bogus
run 0 bash "$scratch/scripts/gate.sh" --help

# --- машиночитаемое состояние полного прогона ---
# Шаги подменены короткими командами: они пишут те же отчёты, что настоящие шаги,
# и Notes в журнал вызовов, чтобы тест видел, что именно перезапускалось.
export SCROLL_CASES
SCROLL_CASES=$(paste -sd, scripts/gate/scroll-cases.txt)
new_gate_repo() {
    local dir=$1
    mkdir -p "$dir/scripts/gate"
    cat >"$dir/scripts/gate/advisories.py" <<'PYTHON'
import os
print("fixture advisories")
raise SystemExit(int(os.getenv("FAKE_ADVISORIES", "0")))
PYTHON
    cp scripts/gate.sh scripts/lease.sh "$dir/scripts/"
    cp scripts/gate/scroll-cases.txt "$dir/scripts/gate/"
    chmod 0755 "$dir/scripts/gate.sh"
    (
        cd "$dir"
        git init -q
        git config user.email gate@example.invalid
        git config user.name gate
        git config commit.gpgsign false
        printf '.superpowers/\ntarget/\n' >.gitignore
        : >tracked
        git add .gitignore tracked scripts
        git commit -qm init
    )
}
g2="$tmp/g2"
new_gate_repo "$g2"
export GATE_FAKE_CALLS="$tmp/g2-calls"
: >"$GATE_FAKE_CALLS"
# shellcheck disable=SC2016 # подмены исполняются через bash -c, где переменные раскрываются
fake_npm='echo "npm $GATE_STEP_MODE" >>"$GATE_FAKE_CALLS"; exit 0'
# shellcheck disable=SC2016
fake_check='mkdir -p target/nextest/default; printf "%s\n" "<testsuites><testsuite name=\"crate-a\"><testcase name=\"mod::flaky\"><failure/></testcase><testcase name=\"mod::ok\"/></testsuite></testsuites>" >target/nextest/default/junit.xml; echo "check $GATE_STEP_MODE" >>"$GATE_FAKE_CALLS"; exit 1'
# shellcheck disable=SC2016
fake_deploy='echo "deploy $GATE_STEP_MODE" >>"$GATE_FAKE_CALLS"; exit 0'
# shellcheck disable=SC2016
fake_web='echo "web $GATE_STEP_MODE" >>"$GATE_FAKE_CALLS"; echo "scroll_passed=$SCROLL_CASES"'
gate2_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="$fake_check"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
)
# Закрываем путь к аттестации даже при зелёных тестах и успешном npm ci.
ga="$tmp/advisories"
new_gate_repo "$ga"
gasha=$(git -C "$ga" rev-parse HEAD)
gadir="$ga/.superpowers/gate/${gasha:0:8}"
gaatt="$ga/.superpowers/gate/$gasha.ok"
ga_env=("${gate2_env[@]}" CANTERLOT_GATE_STEP_CHECK=true GATE_FAKE_CALLS="$tmp/advisory-calls")
run 0 "${ga_env[@]}" bash "$ga/scripts/gate.sh" --runner local --no-attest
run 1 "${ga_env[@]}" FAKE_ADVISORIES=2 bash "$ga/scripts/gate.sh" --runner local
[[ ! -e "$gaatt" ]] || fail 'провал проверки зависимостей дал аттестацию'
grep -qxF $'advisories_exit\t2' "$gadir/state.tsv" || fail 'потерян код проверки зависимостей'
grep -qF 'advisories=2' "$gadir/result.txt" || fail 'нет проверки зависимостей в сводке'
grep -qF 'fixture advisories' "$gadir/advisories.log" || fail 'нет журнала проверки зависимостей'
: >"$tmp/advisory-calls"
run 0 "${ga_env[@]}" bash "$ga/scripts/gate.sh" --runner local --rerun-failed
grep -qx 'advisories_exit=0' "$gaatt" || fail 'успех проверки не попал в аттестацию'
[[ ! -s "$tmp/advisory-calls" ]] || fail 'повторно запущены прошедшие шаги'
# Успех в эти же сутки переиспользуется даже при недоступности OSV.
run 0 "${ga_env[@]}" FAKE_ADVISORIES=2 bash "$ga/scripts/gate.sh" --runner local --rerun-failed --no-attest
sed -i 's/^advisories_day.*/advisories_day\t2000-01-01/' "$gadir/state.tsv"
run 1 "${ga_env[@]}" FAKE_ADVISORIES=2 bash "$ga/scripts/gate.sh" --runner local --rerun-failed --no-attest
# Старый или неполный результат нельзя принять за успех при перезапуске.
sed -i '/^advisories_exit/d' "$gadir/state.tsv"
run 1 "${ga_env[@]}" FAKE_ADVISORIES=1 bash "$ga/scripts/gate.sh" --runner local --rerun-failed --no-attest

run 1 "${gate2_env[@]}" bash "$g2/scripts/gate.sh" --no-attest
short=$(git -C "$g2" rev-parse --short=8 HEAD)
state="$g2/.superpowers/gate/$short/state.tsv"
[[ -f "$state" ]] || fail 'нет машиночитаемого состояния прогона'
grep -qF $'schema\t1' "$state" || fail 'нет schema в состоянии'
grep -qF "$(printf 'sha\t%s' "$(git -C "$g2" rev-parse HEAD)")" "$state" || fail 'нет полного sha в состоянии'
grep -qF $'completed\t1' "$state" || fail 'нет признака завершения в состоянии'
grep -qF $'npm_ci_exit\t0' "$state" || fail 'нет кода npm ci в состоянии'
grep -qF $'check_exit\t1' "$state" || fail 'нет кода check в состоянии'
grep -qF $'check_failed\ttests' "$state" || fail 'падение check не отнесено к тестам'
grep -qF $'rust_fail\trust|crate-a|mod::flaky' "$state" || fail 'нет идентичности упавшего Rust-теста'
grep -qF $'deploy_exit\tskipped' "$state" || fail 'нет пропущенного deploy в состоянии'
if grep -qF $'rust_fail\trust|crate-a|mod::ok' "$state"; then fail 'прошедший тест попал в упавшие'; fi

# --- перезапуск только упавших тестов ---
# Подмена check пишет junit с указанным FAKE_CHECK_FAIL (или без падений, если none).
# shellcheck disable=SC2016
fake_check_rerun='
echo "check $GATE_STEP_MODE [$GATE_STEP_SELECTION]" >>"$GATE_FAKE_CALLS"
mkdir -p target/nextest/default
if [[ "$FAKE_CHECK_FAIL" == none ]]; then
  printf "%s\n" "<testsuites><testsuite name=\"crate-a\"><testcase name=\"mod::flaky\"/></testsuite></testsuites>" >target/nextest/default/junit.xml
  exit 0
fi
printf "%s\n" "<testsuites><testsuite name=\"crate-a\"><testcase name=\"$FAKE_CHECK_FAIL\"><failure/></testcase></testsuite></testsuites>" >target/nextest/default/junit.xml
exit 1
'
rerun_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="$fake_check_rerun"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
)
# Первый прогон в g2 уже оставил состояние с упавшим mod::flaky. Перезапуск должен
# тронуть только check, с точным фильтром, и принять тест, который прошёл во второй раз.
export FAKE_CHECK_FAIL=none
: >"$GATE_FAKE_CALLS"
run 0 "${rerun_env[@]}" bash "$g2/scripts/gate.sh" --rerun-failed --no-attest
[[ $(grep -c '^check ' "$GATE_FAKE_CALLS") == 1 ]] || fail 'перезапуск не вызвал check'
if grep -qE '^(npm|deploy|web) ' "$GATE_FAKE_CALLS"; then fail 'перезапуск задел прошедшие шаги'; fi
grep -qF 'check tests [' "$GATE_FAKE_CALLS" || fail 'check вызван не в режиме tests'
grep -qF 'binary_id(=crate-a) & test(=mod::flaky)' "$GATE_FAKE_CALLS" \
    || fail 'в выборку не попал точный фильтр упавшего теста'
grep -qF $'mode\trerun' "$state" || fail 'режим rerun не записан'
grep -qF $'check_exit\t0' "$state" || fail 'успешный перезапуск не дал check_exit=0'
grep -qF $'flaky\trust|crate-a|mod::flaky' "$state" || fail 'нет отметки нестабильного теста'
grep -qF $'rerun_done\trust|crate-a|mod::flaky' "$state" || fail 'нет отметки использованного перезапуска'
started_full=$(awk -F '\t' '$1=="started"{print $2}' "$state")
grep -qF "$(printf 'rerun_of\t%s' "$started_full")" "$state" || fail 'rerun_of не сохранил время первого прогона'

# Второй прогон того же теста падает: гейт обязан провалиться и запретить ещё один перезапуск.
g3="$tmp/g3"
new_gate_repo "$g3"
export FAKE_CHECK_FAIL=mod::flaky
run 1 "${rerun_env[@]}" bash "$g3/scripts/gate.sh" --no-attest
short3=$(git -C "$g3" rev-parse --short=8 HEAD)
state3="$g3/.superpowers/gate/$short3/state.tsv"
# Перезапуск того же теста, который падает снова, — настоящий провал гейта.
run 1 "${rerun_env[@]}" bash "$g3/scripts/gate.sh" --rerun-failed --no-attest
grep -qF $'rerun_done\trust|crate-a|mod::flaky' "$state3" || fail 'после второго падения нет отметки перезапуска'
grep -qF $'flaky\trust|crate-a|mod::flaky' "$state3" && fail 'повторно упавший тест помечен нестабильным'
: >"$GATE_FAKE_CALLS"
run 1 "${rerun_env[@]}" bash "$g3/scripts/gate.sh" --rerun-failed --no-attest
grep -q 'уже перезапускался' "$out" || { cat "$out" >&2; fail 'нет отказа на повторный перезапуск теста'; }
[[ ! -s "$GATE_FAKE_CALLS" ]] || fail 'после отказа шаги всё же вызывались'

# Перезапуск возможен только для того же коммита и чистого дерева.
printf 'next\n' >>"$g3/tracked"
git -C "$g3" add tracked && git -C "$g3" commit -qm next
# С --runner local по-прежнему отказ: перезапуск требует состояние ровно этого HEAD.
# При prefer без состояния вместо отказа был бы полный гейт, поэтому здесь явно local.
run 1 "${rerun_env[@]}" bash "$g3/scripts/gate.sh" --runner local --rerun-failed --no-attest
grep -q 'нет состояния предыдущего' "$out" || { cat "$out" >&2; fail 'нет отказа для другого sha'; }
g4="$tmp/g4"
new_gate_repo "$g4"
run 1 "${rerun_env[@]}" bash "$g4/scripts/gate.sh" --no-attest
printf 'грязно\n' >"$g4/stray"
run 1 "${rerun_env[@]}" bash "$g4/scripts/gate.sh" --rerun-failed --no-attest
grep -q 'грязная' "$out" || { cat "$out" >&2; fail 'нет отказа для грязного дерева'; }
export FAKE_CHECK_FAIL=none

# --- аттестация после перезапуска: прежние ключи плюс rerun_of и flaky ---
g5="$tmp/g5"
new_gate_repo "$g5"
export FAKE_CHECK_FAIL=mod::flaky
run 1 "${rerun_env[@]}" bash "$g5/scripts/gate.sh"
g5short=$(git -C "$g5" rev-parse --short=8 HEAD)
first_started=$(awk -F '\t' '$1=="started"{print $2}' "$g5/.superpowers/gate/$g5short/state.tsv")
export FAKE_CHECK_FAIL=none
run 0 "${rerun_env[@]}" bash "$g5/scripts/gate.sh" --rerun-failed
att="$g5/.superpowers/gate/$(git -C "$g5" rev-parse HEAD).ok"
[[ -s "$att" ]] || fail 'перезапуск не записал аттестацию'
for key in sha started finished duration_s npm_ci_exit check_exit deploy_exit web_exit logs; do
    grep -q "^$key=" "$att" || fail "в аттестации нет ключа $key"
done
grep -q '^npm_ci_exit=0$' "$att" || fail 'аттестация: npm_ci_exit не обнулился'
grep -q '^check_exit=0$' "$att" || fail 'аттестация: check_exit не обнулился'
grep -q "^rerun_of=$first_started$" "$att" || fail 'аттестация: нет rerun_of времени первого прогона'
grep -qF 'flaky=rust|crate-a|mod::flaky' "$att" || fail 'аттестация: нет строки flaky'
grep -q '^test_seams=1$' "$att" || fail 'аттестация с тестовыми швами не помечена test_seams=1'
grep -q 'ВНИМАНИЕ: включены тестовые швы' "$out" || fail 'нет громкого предупреждения о тестовых швах'
grep -qF $'seams\t1' "$state" || fail 'в состоянии нет отметки о тестовых швах'
grep -q 'отчёт о нестабильных тестах' "$out" || fail 'нет отчёта о нестабильных тестах'
grep -q 'flaky-tests.md' "$out" || fail 'нет напоминания про flaky-tests.md'

# shellcheck disable=SC2016
fake_check_pass_early='echo "check $GATE_STEP_MODE" >>"$GATE_FAKE_CALLS"; exit 0'

# --- грязное дерево не отмывается перезапуском ---
# Шаг check «проверяет» рабочую копию: проходит, только когда в src.txt исправленное
# содержимое. Закоммичено сломанное, поэтому на чистом коммите check обязан упасть.
# shellcheck disable=SC2016
fake_check_tree='echo "check ran on: $(cat src.txt)" >>"$GATE_FAKE_CALLS"; grep -qx fixed src.txt'
tree_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="$fake_check_tree"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
)
new_tree_repo() {
    new_gate_repo "$1"
    printf 'broken\n' >"$1/src.txt"
    git -C "$1" add src.txt
    git -C "$1" commit -qm src
}
gd="$tmp/gd"
new_tree_repo "$gd"
gdsha=$(git -C "$gd" rev-parse HEAD)
gdstate="$gd/.superpowers/gate/${gdsha:0:8}/state.tsv"
gdatt="$gd/.superpowers/gate/$gdsha.ok"
# Проход --no-attest с незакоммиченной правкой зелёный; состояние помнит, что дерево было грязным.
printf 'fixed\n' >"$gd/src.txt"
run 0 "${tree_env[@]}" bash "$gd/scripts/gate.sh" --runner local --no-attest
grep -qF $'tree\tdirty' "$gdstate" || { cat "$gdstate" >&2; fail 'состояние прохода на грязном дереве не помечено tree=dirty'; }
# Правку убрали: HEAD тот же, дерево чистое. Перезапуск не вправе аттестовать коммит по шагам,
# которые прошли на другом содержимом.
git -C "$gd" checkout -q -- src.txt
: >"$GATE_FAKE_CALLS"
run 1 "${tree_env[@]}" bash "$gd/scripts/gate.sh" --runner local --rerun-failed
grep -q 'грязном дереве' "$out" || { cat "$out" >&2; fail 'нет отказа перезапуску после прохода на грязном дереве'; }
[[ ! -e "$gdatt" ]] || fail 'перезапуск аттестовал коммит по шагам, пройденным на грязном дереве'
[[ ! -s "$GATE_FAKE_CALLS" ]] || fail 'после отказа шаги всё же вызывались'
# Перезапуск без аттестации разрешён, но метку не снимает: следующий перезапуск с аттестацией
# отказывает так же.
run 0 "${tree_env[@]}" bash "$gd/scripts/gate.sh" --runner local --rerun-failed --no-attest
grep -qF $'tree\tdirty' "$gdstate" || fail 'перезапуск --no-attest снял метку грязного дерева'
run 1 "${tree_env[@]}" bash "$gd/scripts/gate.sh" --runner local --rerun-failed
[[ ! -e "$gdatt" ]] || fail 'метка грязного дерева отмыта перезапуском --no-attest'
# Полный гейт на чистом коммите гоняет шаги заново и падает на сломанном содержимом.
run 1 "${tree_env[@]}" bash "$gd/scripts/gate.sh" --runner local
grep -qF 'check ran on: broken' "$GATE_FAKE_CALLS" || fail 'полный гейт не проверил закоммиченное содержимое'
grep -qF $'tree\tclean' "$gdstate" || fail 'проход на чистом дереве не помечен tree=clean'
[[ ! -e "$gdatt" ]] || fail 'аттестация записана при упавшем check'

# Дерево стало грязным за проход с аттестацией: аттестации нет, и перезапуск после уборки
# её тоже не даёт.
# shellcheck disable=SC2016
fake_check_dirties='echo "check dirties" >>"$GATE_FAKE_CALLS"; : >stray; exit 0'
ge="$tmp/ge"
new_gate_repo "$ge"
gesha=$(git -C "$ge" rev-parse HEAD)
run 1 "${tree_env[@]}" CANTERLOT_GATE_STEP_CHECK="$fake_check_dirties" bash "$ge/scripts/gate.sh" --runner local
grep -q 'стала грязной' "$out" || { cat "$out" >&2; fail 'нет отказа в аттестации, когда дерево стало грязным за проход'; }
grep -qF $'tree\tdirty' "$ge/.superpowers/gate/${gesha:0:8}/state.tsv" || fail 'дерево, ставшее грязным за проход, не помечено tree=dirty'
rm -f "$ge/stray"
run 1 "${tree_env[@]}" CANTERLOT_GATE_STEP_CHECK="$fake_check_dirties" bash "$ge/scripts/gate.sh" --runner local --rerun-failed
[[ ! -e "$ge/.superpowers/gate/$gesha.ok" ]] || fail 'перезапуск аттестовал проход, за который дерево стало грязным'

# Дерево было грязным между шагами и стало чистым к концу прохода (шаг npm оставил файл, шаг check
# его убрал): проверки в начале и в конце этого не видят, аттестации всё равно нет.
# shellcheck disable=SC2016
fake_npm_dirties='echo "npm dirties" >>"$GATE_FAKE_CALLS"; : >stray; exit 0'
# shellcheck disable=SC2016
fake_check_cleans='echo "check cleans" >>"$GATE_FAKE_CALLS"; rm -f stray; exit 0'
gm="$tmp/gm"
new_gate_repo "$gm"
gmsha=$(git -C "$gm" rev-parse HEAD)
run 1 "${tree_env[@]}" CANTERLOT_GATE_STEP_NPM="$fake_npm_dirties" CANTERLOT_GATE_STEP_CHECK="$fake_check_cleans" \
    bash "$gm/scripts/gate.sh" --runner local
grep -q 'HEAD смещался за проход' "$out" || { cat "$out" >&2; fail 'нет отказа, когда дерево было грязным между шагами'; }
grep -q 'после шага npm' "$gm/.superpowers/gate/${gmsha:0:8}/npm-ci.log" || fail 'лог шага npm не называет грязное дерево'
[[ ! -e "$gm/.superpowers/gate/$gmsha.ok" ]] || fail 'аттестация записана, хотя дерево было грязным между шагами'
grep -qF $'tree\tdirty' "$gm/.superpowers/gate/${gmsha:0:8}/state.tsv" || fail 'грязное между шагами дерево не помечено tree=dirty'

# Состояние старого формата (без ключа tree) чистоты не доказывает: с аттестацией — отказ.
gf="$tmp/gf"
new_gate_repo "$gf"
gfsha=$(git -C "$gf" rev-parse HEAD)
run 0 "${tree_env[@]}" CANTERLOT_GATE_STEP_CHECK="$fake_check_pass_early" bash "$gf/scripts/gate.sh" --runner local
gfstate="$gf/.superpowers/gate/${gfsha:0:8}/state.tsv"
grep -qF $'tree\tclean' "$gfstate" || fail 'зелёный проход на чистом дереве не помечен tree=clean'
rm -f "$gf/.superpowers/gate/$gfsha.ok"
# Состояние чистого прохода перезапуск принимает, как раньше.
run 0 "${tree_env[@]}" CANTERLOT_GATE_STEP_CHECK="$fake_check_pass_early" bash "$gf/scripts/gate.sh" --runner local --rerun-failed
[[ -s "$gf/.superpowers/gate/$gfsha.ok" ]] || fail 'перезапуск после чистого прохода не записал аттестацию'
rm -f "$gf/.superpowers/gate/$gfsha.ok"
awk -F '\t' '$1!="tree"' "$gfstate" >"$tmp/gf-state-old"
cp "$tmp/gf-state-old" "$gfstate"
run 1 "${tree_env[@]}" CANTERLOT_GATE_STEP_CHECK="$fake_check_pass_early" bash "$gf/scripts/gate.sh" --runner local --rerun-failed
grep -q 'грязном дереве' "$out" || { cat "$out" >&2; fail 'состояние без ключа tree принято перезапуском с аттестацией'; }
[[ ! -e "$gf/.superpowers/gate/$gfsha.ok" ]] || fail 'перезапуск аттестовал состояние без признака чистого дерева'

# --- идентичности наборов выката ---
# shellcheck disable=SC2016
fake_check_pass='echo "check $GATE_STEP_MODE" >>"$GATE_FAKE_CALLS"; exit 0'
# shellcheck disable=SC2016
fake_deploy_fail='
echo "deploy $GATE_STEP_MODE [$GATE_STEP_SELECTION]" >>"$GATE_FAKE_CALLS"
mkdir -p "$RUN_LOG_DIR"
for t in changed release; do
  if [[ "$FAKE_DEPLOY_FAIL" == "$t" ]]; then printf "1 5\n" >"$RUN_LOG_DIR/$t.rc"; else printf "0 5\n" >"$RUN_LOG_DIR/$t.rc"; fi
done
[[ "$FAKE_DEPLOY_FAIL" == none ]]
'
# shellcheck disable=SC2016
fake_web_fail='
echo "web $GATE_STEP_MODE [$GATE_STEP_SELECTION]" >>"$GATE_FAKE_CALLS"
[[ "$FAKE_WEB_FAIL" == none ]] && echo "scroll_passed=$SCROLL_CASES"
'
web_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=1
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="$fake_check_pass"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy_fail" CANTERLOT_GATE_STEP_WEB="$fake_web_fail"
)
g6="$tmp/g6"
new_gate_repo "$g6"
export FAKE_DEPLOY_FAIL=release FAKE_WEB_FAIL=none
run 1 "${web_env[@]}" bash "$g6/scripts/gate.sh" --no-attest
g6short=$(git -C "$g6" rev-parse --short=8 HEAD)
state6="$g6/.superpowers/gate/$g6short/state.tsv"
grep -qF $'deploy_fail\tdeploy|release' "$state6" || fail 'нет идентичности упавшего набора выката'
grep -qF $'deploy_failed\ttests' "$state6" || fail 'падение deploy не отнесено к тестам'
export FAKE_DEPLOY_FAIL=none
: >"$GATE_FAKE_CALLS"
run 0 "${web_env[@]}" bash "$g6/scripts/gate.sh" --rerun-failed --no-attest
if grep -qE '^(npm|check|web) ' "$GATE_FAKE_CALLS"; then fail 'перезапуск задел прошедшие шаги npm/check/web'; fi
grep -qF 'deploy tests [release]' "$GATE_FAKE_CALLS" || fail 'deploy не перезапустил только упавший набор'
grep -qF "$(printf 'flaky\tdeploy|release')" "$state6" || fail 'нет отметки flaky для deploy|release'

# Веб-шаг после падения повторяется целиком.
g8="$tmp/g8"
new_gate_repo "$g8"
cp scripts/gate/fake-check-web.sh "$g8/scripts/check-web.sh"
git -C "$g8" add scripts/check-web.sh
git -C "$g8" commit -qm web
web_real_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="$fake_check_pass"
)
: >"$GATE_FAKE_CALLS"
run 1 "${web_real_env[@]}" bash "$g8/scripts/gate.sh" --no-attest
state8="$g8/.superpowers/gate/$(git -C "$g8" rev-parse --short=8 HEAD)/state.tsv"
grep -qF $'web_failed\tother' "$state8" || fail 'падение веба без идентичностей отнесено к тестам'
: >"$GATE_FAKE_CALLS"
run 1 "${web_real_env[@]}" bash "$g8/scripts/gate.sh" --rerun-failed --no-attest
grep -qF 'check-web full' "$GATE_FAKE_CALLS" || fail 'перезапуск не повторил весь веб'
if grep -qE '^(npm|check) ' "$GATE_FAKE_CALLS"; then fail 'перезапуск задел прошедшие шаги npm/check'; fi

# Один нулевой код веба не доказывает запуск браузера. После исправления
# повторяется весь веб, а для переиспользования нужны согласованные результаты.
gscroll="$tmp/scroll"
new_gate_repo "$gscroll"
scroll_sha=$(git -C "$gscroll" rev-parse HEAD)
scroll_dir="$gscroll/.superpowers/gate/${scroll_sha:0:8}"
scroll_att="$gscroll/.superpowers/gate/$scroll_sha.ok"
scroll_gate=(bash "$gscroll/scripts/gate.sh" --runner local)
run 1 "${web_real_env[@]}" CANTERLOT_GATE_STEP_WEB=true "${scroll_gate[@]}"
[[ ! -e "$scroll_att" ]] || fail 'нулевой код без Chromium дал аттестацию'
: >"$GATE_FAKE_CALLS"
run 0 "${web_real_env[@]}" CANTERLOT_GATE_STEP_WEB="$fake_web" "${scroll_gate[@]}" --rerun-failed
grep -qx 'web full' "$GATE_FAKE_CALLS" || fail 'нет полного повтора веба после пропуска Chromium'
grep -qxF "scroll_passed=$SCROLL_CASES" "$scroll_att" || fail 'нет списка проверок Chromium'
rm -f "$scroll_att"
cp "$scroll_dir/state.tsv" "$tmp/scroll-state"
for fault in missing duplicate incomplete log; do
    cp "$tmp/scroll-state" "$scroll_dir/state.tsv"
    case "$fault" in
        missing) sed -i '/^scroll_passed/d' "$scroll_dir/state.tsv" ;;
        duplicate) printf 'scroll_passed\tfailed\n' >>"$scroll_dir/state.tsv" ;;
        incomplete) sed -i 's/^scroll_passed.*/scroll_passed\treturn-touch/' "$scroll_dir/state.tsv" ;;
        log) rm "$scroll_dir/web.log" ;;
    esac
    run 1 "${web_real_env[@]}" CANTERLOT_GATE_STEP_WEB="$fake_web" "${scroll_gate[@]}" --rerun-failed
    [[ ! -e "$scroll_att" ]] || fail "переиспользован веб без доказательства ($fault)"
done

# --- логи проходов, причины падений и отчёт о нестабильных тестах ---
# Подмена check печатает вывод nextest, как он ложится в check.log: заголовок FAIL, блоки
# stdout/stderr и итоговые блоки `--- STDERR:`. Следом она, как check.sh --all, прогоняет
# canterlot-speech с тем же профилем и перезаписывает junit.xml зелёным отчётом: упавшие
# тесты воркспейса остаются только в check.log. FAKE_CHECK_FAIL — имена упавших тестов
# через пробел (none — всё зелёно); mod::long печатает 16 строк паники.
fake_nextest="$tmp/fake-nextest-check.sh"
cat >"$fake_nextest" <<'FAKE'
#!/usr/bin/env bash
echo "check $GATE_STEP_MODE [$GATE_STEP_SELECTION]" >>"$GATE_FAKE_CALLS"
mkdir -p target/nextest/default
if [[ "$FAKE_CHECK_FAIL" == none ]]; then
    echo '     Summary [   1.000s] 1 tests run: 1 passed, 0 skipped'
    printf '%s\n' '<testsuites><testsuite name="canterlot-speech"><testcase name="speech::ok"/></testsuite></testsuites>' \
        >target/nextest/default/junit.xml
    exit 0
fi
echo '    Starting 5330 tests across 80 binaries'
n=0
for t in $FAKE_CHECK_FAIL; do
    n=$((n + 1))
    echo "        FAIL [   0.028s] ($n/5330) crate-a $t"
    echo '  stdout ───'
    echo
    echo '    running 1 test'
    echo "    test $t ... FAILED"
    echo
    echo '  stderr ───'
    echo
    echo "    thread '$t' panicked at src/lib.rs:10:5:"
    echo '    assertion `left == right` failed'
    echo '      left: 1'
    echo '     right: 2'
    echo
done
echo '------------'
echo "     Summary [   1.000s] 5330 tests run: 5329 passed, $n failed, 0 skipped"
for t in $FAKE_CHECK_FAIL; do
    echo "        FAIL [   0.028s] (4385/5330) crate-a $t"
done
for t in $FAKE_CHECK_FAIL; do
    echo "--- STDERR:              crate-a $t ---"
    if [[ "$t" == mod::long ]]; then
        for i in $(seq 1 16); do echo "thread '$t' panicked at src/long.rs:$i:1:"; done
    else
        echo "thread '$t' panicked at src/lib.rs:10:5:"
        echo 'assertion `left == right` failed'
        echo '  left: 1'
        echo ' right: 2'
        echo 'note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace'
    fi
    echo
done
printf '%s\n' '<testsuites><testsuite name="canterlot-speech"><testcase name="speech::ok"/></testsuite></testsuites>' \
    >target/nextest/default/junit.xml
exit 1
FAKE
nextest_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="bash $fake_nextest"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
)
g9="$tmp/g9"
new_gate_repo "$g9"
g9short=$(git -C "$g9" rev-parse --short=8 HEAD)
g9dir="$g9/.superpowers/gate/$g9short"
export FAKE_CHECK_FAIL="mod::flaky mod::long mod::c mod::d mod::e mod::f mod::g"
run 1 "${nextest_env[@]}" bash "$g9/scripts/gate.sh" --no-attest
# Упавшие тесты берутся и из check.log: junit.xml перезаписан отчётом canterlot-speech.
grep -qF $'rust_fail\trust|crate-a|mod::flaky' "$g9dir/state.tsv" \
    || fail 'упавший тест воркспейса потерян, когда junit.xml перезаписан отчётом другого прогона'
grep -qF $'check_failed\ttests' "$g9dir/state.tsv" || fail 'падение check при перезаписанном junit не отнесено к тестам'
[[ $(grep -c '^rust_fail' "$g9dir/state.tsv") == 7 ]] || fail 'в состоянии не семь упавших тестов'
# Сводка: причины падений первых пяти тестов, не больше 12 строк на тест.
grep -qF 'причины падений' "$out" || { cat "$out" >&2; fail 'сводка не печатает причины падений'; }
grep -qF "panicked at src/lib.rs:10:5:" "$out" || fail 'в сводке нет строки panicked at'
grep -qF 'left: 1' "$out" || fail 'в сводке нет строк assertion left/right'
if grep -qF 'RUST_BACKTRACE' "$out"; then fail 'в причины попала строка note про backtrace'; fi
grep -qF 'mod::e' "$out" || fail 'в сводке нет пятого упавшего теста'
if grep -qE ' mod::f$' "$g9dir/failures.txt"; then fail 'причины показаны для шестого теста'; fi
grep -qF 'и ещё 2' "$out" || { cat "$out" >&2; fail 'нет пометки о непоказанных тестах'; }
[[ $(grep -c 'src/long.rs' "$out") == 12 ]] || { cat "$out" >&2; fail 'причина одного теста не обрезана до 12 строк'; }
[[ -s "$g9dir/failures.txt" ]] || fail 'причины не сохранены в failures.txt'
[[ ! -d "$g9dir/pass-1" ]] || fail 'после первого прохода уже есть pass-1'

# Зелёный перезапуск: упавший в первом проходе вывод остаётся в pass-1, верхний уровень —
# последний проход.
export FAKE_CHECK_FAIL=none
run 0 "${nextest_env[@]}" bash "$g9/scripts/gate.sh" --rerun-failed --no-attest
[[ -f "$g9dir/pass-1/check.log" ]] || fail 'нет pass-1/check.log'
grep -qF "panicked at src/lib.rs:10:5:" "$g9dir/pass-1/check.log" || fail 'в pass-1/check.log нет падения первого прохода'
[[ -f "$g9dir/pass-1/result.txt" && -f "$g9dir/pass-1/state.tsv" ]] || fail 'в pass-1 нет result.txt или state.tsv'
if grep -qF 'panicked at' "$g9dir/check.log"; then fail 'check.log верхнего уровня не относится к последнему проходу'; fi
[[ -f "$g9dir/web.log" && -f "$g9dir/npm-ci.log" ]] || fail 'пропущенные шаги потеряли логи на верхнем уровне'
grep -qF 'check tests [' "$GATE_FAKE_CALLS" || fail 'перезапуск не в режиме tests'
grep -qF 'binary_id(=crate-a) & test(=mod::flaky)' "$GATE_FAKE_CALLS" || fail 'в фильтр перезапуска не попал тест из check.log'
[[ -f "$g9dir/failures.txt" ]] && fail 'failures.txt последнего зелёного прохода не убран'
# Отчёт: тест назван нестабильным, рядом путь к логу первого прохода и причина.
sed -n '/отчёт о нестабильных тестах/,$p' "$out" >"$tmp/flaky-report"
grep -qF 'rust|crate-a|mod::flaky' "$tmp/flaky-report" || { cat "$out" >&2; fail 'в отчёте нет нестабильного теста'; }
grep -qF ".superpowers/gate/$g9short/pass-1/check.log" "$tmp/flaky-report" || { cat "$tmp/flaky-report" >&2; fail 'в отчёте нет пути к логу первого прохода'; }
grep -qF 'panicked at src/lib.rs:10:5:' "$tmp/flaky-report" || fail 'в отчёте нет причины первого прохода'
if grep -qF '  нет' "$tmp/flaky-report"; then fail 'отчёт пуст при нестабильном тесте'; fi
grep -qF $'flaky\trust|crate-a|mod::flaky\tpass-1' "$g9dir/state.tsv" || fail 'в состоянии нет прохода с падением'
# Старое состояние без третьего поля читается: тест остаётся в списке, пути нет.
awk -F '\t' -v OFS='\t' '$1=="flaky"{print $1,$2;next}{print}' "$g9dir/state.tsv" >"$tmp/g9-state-old"
cp "$tmp/g9-state-old" "$g9dir/state.tsv"
rm -rf "$g9dir/pass-1"
run 0 "${nextest_env[@]}" bash "$g9/scripts/gate.sh" --rerun-failed --no-attest
sed -n '/отчёт о нестабильных тестах/,$p' "$out" >"$tmp/flaky-report"
grep -qF 'rust|crate-a|mod::flaky' "$tmp/flaky-report" || fail 'старое состояние: тест пропал из отчёта'
[[ -d "$g9dir/pass-1" ]] || fail 'повторный перезапуск не сохранил проход'

# --- перезапуск тестов речи отдельно от воркспейса ---
# canterlot-speech идёт отдельным запуском (воркспейс его исключает), поэтому упавшие тесты
# речи уходят в свой фильтр: GATE_STEP_SELECTION — воркспейс, GATE_STEP_SELECTION_SPEECH — речь.
# Подмена в полном режиме печатает падения из FAKE_CHECK_FAIL («бинарник тест» через `;`),
# в режиме tests записывает оба фильтра и проходит.
fake_speech_check="$tmp/fake-speech-check.sh"
cat >"$fake_speech_check" <<'FAKE'
#!/usr/bin/env bash
echo "check $GATE_STEP_MODE [$GATE_STEP_SELECTION] speech [$GATE_STEP_SELECTION_SPEECH]" >>"$GATE_FAKE_CALLS"
mkdir -p target/nextest/default
if [[ "$GATE_STEP_MODE" == tests ]]; then
    exit 0
fi
IFS=';' read -ra failing <<<"$FAKE_CHECK_FAIL"
for item in "${failing[@]}"; do
    echo "        FAIL [   0.028s] (1/9) $item"
done
exit 1
FAKE
speech_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="bash $fake_speech_check"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
)
speech_case() {
    local name=$1 failing=$2
    local dir="$tmp/g-speech-$name"
    new_gate_repo "$dir"
    export FAKE_CHECK_FAIL=$failing
    run 1 "${speech_env[@]}" bash "$dir/scripts/gate.sh" --no-attest
    : >"$GATE_FAKE_CALLS"
    run 0 "${speech_env[@]}" bash "$dir/scripts/gate.sh" --rerun-failed --no-attest
    [[ $(grep -c '^check ' "$GATE_FAKE_CALLS") == 1 ]] || fail "$name: перезапуск не вызвал check ровно один раз"
    speech_call=$(grep '^check ' "$GATE_FAKE_CALLS")
}
# Только речь: воркспейсный фильтр пуст, речь получает свой.
speech_case speech-only 'canterlot-speech::silero speech::vad_loads'
grep -qF 'check tests [] speech [(binary_id(=canterlot-speech::silero) & test(=speech::vad_loads))]' <<<"$speech_call" \
    || fail "только речь: неверные фильтры: $speech_call"
# Только воркспейс: фильтр речи пуст.
speech_case workspace-only 'crate-a mod::flaky'
grep -qF 'check tests [(binary_id(=crate-a) & test(=mod::flaky))] speech []' <<<"$speech_call" \
    || fail "только воркспейс: неверные фильтры: $speech_call"
# Оба: каждый тест попадает ровно в свой фильтр; библиотечный binary id речи без `::`.
speech_case both 'crate-a mod::flaky;canterlot-speech speech::lib_case;canterlot-speech::silero speech::vad_loads'
grep -qF 'check tests [(binary_id(=crate-a) & test(=mod::flaky))] speech [(binary_id(=canterlot-speech) & test(=speech::lib_case)) | (binary_id(=canterlot-speech::silero) & test(=speech::vad_loads))]' <<<"$speech_call" \
    || fail "оба набора: неверные фильтры: $speech_call"
# Крейт, чьё имя лишь начинается с canterlot-speech, речью не считается.
speech_case lookalike 'canterlot-speechx::t speech::t'
grep -qF 'check tests [(binary_id(=canterlot-speechx::t) & test(=speech::t))] speech []' <<<"$speech_call" \
    || fail "крейт canterlot-speechx принят за речь: $speech_call"
unset FAKE_CHECK_FAIL

# --- настоящая сборка выпуска: шаг гейта по изменённым входам ---
# Нужна — идёт `build-release.sh --gate` (в тесте подменена командой); нужна, но docker нет или
# гейт в контейнере — честный skipped с причиной в состоянии и аттестации; не нужна — skipped.
# shellcheck disable=SC2016 # подмена исполняется через bash -c, где переменные раскрываются
fake_rb='echo "release_build $GATE_STEP_MODE" >>"$GATE_FAKE_CALLS"; echo "build log line"; exit "${FAKE_RB_EXIT:-0}"'
fake_docker_ok="$tmp/fake-docker-ok"
printf '#!/bin/sh\nexit 0\n' >"$fake_docker_ok"
chmod 0755 "$fake_docker_ok"
fake_docker_down="$tmp/fake-docker-down"
printf '#!/bin/sh\nexit 1\n' >"$fake_docker_down"
chmod 0755 "$fake_docker_down"
rb_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK='exit 0'
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
    CANTERLOT_GATE_STEP_RELEASE_BUILD="$fake_rb"
)
rb_repo() {
    local dir="$tmp/g-rb-$1"
    new_gate_repo "$dir"
    printf '%s' "$dir"
}
rb_state() { printf '%s/.superpowers/gate/%s/state.tsv' "$1" "$(git -C "$1" rev-parse --short=8 HEAD)"; }
# Входы не менялись: шаг не идёт, причина записана.
g_rb=$(rb_repo none)
: >"$GATE_FAKE_CALLS"
run 0 "${rb_env[@]}" CANTERLOT_GATE_RELEASE_BUILD_NEEDED=0 CANTERLOT_DOCKER="$fake_docker_ok" \
    bash "$g_rb/scripts/gate.sh" --no-attest
grep -q '^release_build' "$GATE_FAKE_CALLS" && fail 'сборка выпуска пошла без изменённых входов'
grep -qF $'release_build_exit\tskipped' "$(rb_state "$g_rb")" || fail 'нет release_build_exit=skipped'
grep -qF $'release_build_reason\tвходы сборки выпуска не менялись' "$(rb_state "$g_rb")" || fail 'нет причины пропуска'
# Входы менялись, docker есть: идёт, код 0.
g_rb=$(rb_repo run)
: >"$GATE_FAKE_CALLS"
run 0 "${rb_env[@]}" CANTERLOT_GATE_RELEASE_BUILD_NEEDED=1 CANTERLOT_DOCKER="$fake_docker_ok" \
    bash "$g_rb/scripts/gate.sh" --no-attest
grep -qF 'release_build full' "$GATE_FAKE_CALLS" || fail 'сборка выпуска не пошла'
grep -qF $'release_build_exit\t0' "$(rb_state "$g_rb")" || fail 'нет release_build_exit=0'
grep -q 'release_build=0 ' "$g_rb/.superpowers/gate/$(git -C "$g_rb" rev-parse --short=8 HEAD)/result.txt" \
    || fail 'result.txt не несёт release_build'
# Провал сборки проваливает гейт; перезапуск гоняет её заново целиком, а прошедшие шаги не трогает.
g_rb=$(rb_repo fail)
export FAKE_RB_EXIT=3
run 1 "${rb_env[@]}" CANTERLOT_GATE_RELEASE_BUILD_NEEDED=1 CANTERLOT_DOCKER="$fake_docker_ok" \
    bash "$g_rb/scripts/gate.sh" --no-attest
grep -qF 'build log line' "$out" || fail 'провал сборки не показал хвост лога'
grep -qF $'release_build_exit\t3' "$(rb_state "$g_rb")" || fail 'нет release_build_exit=3'
export FAKE_RB_EXIT=0
: >"$GATE_FAKE_CALLS"
run 0 "${rb_env[@]}" CANTERLOT_GATE_RELEASE_BUILD_NEEDED=1 CANTERLOT_DOCKER="$fake_docker_ok" \
    bash "$g_rb/scripts/gate.sh" --rerun-failed --no-attest
grep -qF 'release_build full' "$GATE_FAKE_CALLS" || fail 'перезапуск не повторил сборку выпуска'
if grep -qE '^(npm|deploy|web) ' "$GATE_FAKE_CALLS"; then fail 'перезапуск сборки задел прошедшие шаги'; fi
unset FAKE_RB_EXIT
# Нужна, но docker нет или не отвечает: skipped с причиной и подсказкой, гейт не падает.
for docker_case in "$tmp/no-such-docker:нет docker" "$fake_docker_down:docker не отвечает"; do
    g_rb=$(rb_repo "nodocker-$(basename "${docker_case%%:*}")")
    : >"$GATE_FAKE_CALLS"
    run 0 "${rb_env[@]}" CANTERLOT_GATE_RELEASE_BUILD_NEEDED=1 CANTERLOT_DOCKER="${docker_case%%:*}" \
        bash "$g_rb/scripts/gate.sh" --no-attest
    grep -q '^release_build' "$GATE_FAKE_CALLS" && fail "сборка выпуска пошла без docker: ${docker_case#*:}"
    grep -qF "${docker_case#*:}" "$out" || { cat "$out" >&2; fail "нет причины пропуска: ${docker_case#*:}"; }
    grep -qF 'scripts/build-release.sh --gate' "$out" || fail 'нет подсказки собрать вручную'
    grep -qF $'release_build_exit\tskipped' "$(rb_state "$g_rb")" || fail 'пропуск без docker не записан'
    grep -qF "release_build_reason	${docker_case#*:}" "$(rb_state "$g_rb")" || fail 'причина пропуска не записана в состояние'
done
# Гейт в контейнере: то же самое, docker в нём заглушка и не должен считаться рабочим.
g_rb=$(rb_repo container)
: >"$GATE_FAKE_CALLS"
run 0 "${rb_env[@]}" CANTERLOT_GATE_RELEASE_BUILD_NEEDED=1 CANTERLOT_GATE_CONTAINER=1 CANTERLOT_DOCKER="$fake_docker_ok" \
    bash "$g_rb/scripts/gate.sh" --no-attest
grep -q '^release_build' "$GATE_FAKE_CALLS" && fail 'сборка выпуска пошла в контейнере гейта'
grep -qF 'гейт идёт в контейнере без docker' "$out" || fail 'нет причины пропуска в контейнере'
# Аттестация несёт ключ и причину пропуска (чистый коммит, настоящий путь аттестации).
g_rb=$(rb_repo attest)
run 0 "${rb_env[@]}" CANTERLOT_GATE_RELEASE_BUILD_NEEDED=1 CANTERLOT_DOCKER="$tmp/no-such-docker" \
    bash "$g_rb/scripts/gate.sh"
att="$g_rb/.superpowers/gate/$(git -C "$g_rb" rev-parse HEAD).ok"
grep -qx 'release_build_exit=skipped' "$att" || fail 'аттестация без release_build_exit=skipped'
grep -qx 'release_build_note=нет docker (.*)' "$att" || fail 'аттестация без причины пропуска'

# --- нагрузочный профиль stress: версия X.Y.0, --stress и перезапуск ---
# Подмена stress пишет свой junit и падает на FAKE_STRESS_FAIL, как настоящий профиль.
# shellcheck disable=SC2016 # переменные раскрываются внутри bash -c
fake_stress='
echo "stress $GATE_STEP_MODE [$GATE_STEP_SELECTION]" >>"$GATE_FAKE_CALLS"
mkdir -p target/nextest/stress
if [[ "${FAKE_STRESS_FAIL:-none}" == none ]]; then
  printf "%s\n" "<testsuites><testsuite name=\"crate-s\"><testcase name=\"mod::slow\"/></testsuite></testsuites>" >target/nextest/stress/junit.xml
  exit 0
fi
printf "%s\n" "<testsuites><testsuite name=\"crate-s\"><testcase name=\"$FAKE_STRESS_FAIL\"><failure/></testcase></testsuite></testsuites>" >target/nextest/stress/junit.xml
exit 1
'
stress_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="$fake_check_pass_early"
    CANTERLOT_GATE_STEP_STRESS="$fake_stress"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
)
new_version_repo() {
    new_gate_repo "$1"
    printf '[workspace.package]\nversion = "%s"\n' "$2" >"$1/Cargo.toml"
    git -C "$1" add Cargo.toml
    git -C "$1" commit -qm version
}
state_of() {
    printf '%s/.superpowers/gate/%s/state.tsv' "$1" "$(git -C "$1" rev-parse --short=8 HEAD)"
}

# Патч-выпуск без --stress профиль пропускает: состояние помнит stress_exit=skipped.
gs1="$tmp/gs-patch"
new_version_repo "$gs1" 1.52.1
: >"$GATE_FAKE_CALLS"
run 0 "${stress_env[@]}" bash "$gs1/scripts/gate.sh" --no-attest
grep -q 'skipped (патч-выпуск без --stress)' "$out" || { cat "$out" >&2; fail 'патч-выпуск не пропустил stress'; }
if grep -q '^stress ' "$GATE_FAKE_CALLS"; then fail 'патч-выпуск всё же запустил stress'; fi
grep -qF $'stress_required\t0' "$(state_of "$gs1")" || fail 'в состоянии нет stress_required=0'
grep -qF $'stress_exit\tskipped' "$(state_of "$gs1")" || fail 'в состоянии нет stress_exit=skipped'

# Явный --stress включает профиль и на патч-выпуске.
: >"$GATE_FAKE_CALLS"
run 0 "${stress_env[@]}" bash "$gs1/scripts/gate.sh" --stress --no-attest
grep -q '^stress full' "$GATE_FAKE_CALLS" || { cat "$GATE_FAKE_CALLS" >&2; fail '--stress не запустил профиль'; }
grep -qF $'stress_exit\t0' "$(state_of "$gs1")" || fail 'успешный stress не дал stress_exit=0'

# Минорный выпуск (X.Y.0) запускает профиль сам, и аттестация это записывает.
gs2="$tmp/gs-minor"
new_version_repo "$gs2" 1.53.0
: >"$GATE_FAKE_CALLS"
run 0 "${stress_env[@]}" bash "$gs2/scripts/gate.sh"
grep -q '^stress full' "$GATE_FAKE_CALLS" || { cat "$GATE_FAKE_CALLS" >&2; fail 'минорный выпуск не запустил stress'; }
gs2att="$gs2/.superpowers/gate/$(git -C "$gs2" rev-parse HEAD).ok"
grep -qx 'stress_exit=0' "$gs2att" || fail 'в аттестации нет stress_exit=0'
grep -q '^stress_duration_s=' "$gs2att" || fail 'в аттестации нет stress_duration_s'
grep -qF $'stress_required\t1' "$(state_of "$gs2")" || fail 'в состоянии нет stress_required=1'

# Перезапуск после падения stress трогает только stress, с точным фильтром и полным
# профилем; прошедший check не перезапускается.
gs3="$tmp/gs-rerun"
new_version_repo "$gs3" 1.53.0
export FAKE_STRESS_FAIL=mod::slow
run 1 "${stress_env[@]}" bash "$gs3/scripts/gate.sh" --no-attest
grep -qF $'stress_failed\ttests' "$(state_of "$gs3")" || fail 'падение stress не отнесено к тестам'
grep -qF $'stress_fail\trust|crate-s|mod::slow' "$(state_of "$gs3")" || fail 'нет идентичности упавшего stress-теста'
export FAKE_STRESS_FAIL=none
: >"$GATE_FAKE_CALLS"
run 0 "${stress_env[@]}" bash "$gs3/scripts/gate.sh" --rerun-failed --no-attest
if grep -qE '^(npm|check|deploy|web) ' "$GATE_FAKE_CALLS"; then fail 'перезапуск stress задел прошедшие шаги'; fi
grep -qF 'stress tests [(binary_id(=crate-s) & test(=mod::slow))]' "$GATE_FAKE_CALLS" \
    || { cat "$GATE_FAKE_CALLS" >&2; fail 'перезапуск stress не взял точный фильтр'; }
grep -qF $'flaky\trust|crate-s|mod::slow' "$(state_of "$gs3")" || fail 'нет отметки flaky для stress'

# Профиль, включённый --stress на патч-выпуске, перезапускается и без флага: состояние
# помнит stress_required=1, иначе упавший шаг тихо стал бы skipped.
gs4="$tmp/gs-stress-flag"
new_version_repo "$gs4" 1.52.1
export FAKE_STRESS_FAIL=mod::slow
run 1 "${stress_env[@]}" bash "$gs4/scripts/gate.sh" --stress --no-attest
export FAKE_STRESS_FAIL=none
: >"$GATE_FAKE_CALLS"
run 0 "${stress_env[@]}" bash "$gs4/scripts/gate.sh" --rerun-failed --no-attest
grep -q '^stress tests ' "$GATE_FAKE_CALLS" || { cat "$GATE_FAKE_CALLS" >&2; fail 'перезапуск забыл профиль из первого прохода'; }
grep -qF $'stress_required\t1' "$(state_of "$gs4")" || fail 'перезапуск снял stress_required=1'

# Битый индекс: git status падает, и проверка чистоты обязана провалиться, а не
# пропустить аттестацию из-за пустого вывода.
printf 'garbage' >"$scratch/.git/index"
run 1 env CANTERLOT_LEASE_DRY=1 bash "$scratch/scripts/gate.sh"
grep -q 'грязная' "$out" || { cat "$out" >&2; fail 'битый индекс не остановил гейт'; }

# --- TMPDIR локального гейта: каталог в памяти, запасной /tmp и явное значение ---
# Подмена check записывает TMPDIR, который видит шаг, и проверяет, что каталог существует.
gt="$tmp/gt"
new_gate_repo "$gt"
seen="$tmp/tmpdir-seen"
# shellcheck disable=SC2016
fake_check_tmp='
printf "%s\n" "$TMPDIR" >"$GATE_TMP_SEEN"
[[ -d "$TMPDIR" ]] || exit 3
mkdir -p target/nextest/default
printf "%s\n" "<testsuites><testsuite name=\"crate-a\"><testcase name=\"mod::ok\"/></testsuite></testsuites>" >target/nextest/default/junit.xml
exit "${FAKE_TMP_EXIT:-0}"
'
tmp_env=(
    env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_DEPLOY_NEEDED=0 GATE_TMP_SEEN="$seen"
    CANTERLOT_GATE_STEP_NPM="$fake_npm" CANTERLOT_GATE_STEP_CHECK="$fake_check_tmp"
    CANTERLOT_GATE_STEP_DEPLOY="$fake_deploy" CANTERLOT_GATE_STEP_WEB="$fake_web"
)
shm_free_kb=$(df -Pk "$shm" | awk 'NR == 2 { print $4 }')
if ((shm_free_kb >= 4 * 1024 * 1024)); then
    rm -f "$seen"
    run 0 "${tmp_env[@]}" bash "$gt/scripts/gate.sh" --runner local --no-attest
    got=$(cat "$seen")
    [[ "$got" =~ ^$shm/cg-[A-Za-z0-9]{6}$ ]] || { cat "$out" >&2; fail "TMPDIR гейта не каталог в памяти: $got"; }
    grep -qF "TMPDIR=$got" "$out" || { cat "$out" >&2; fail 'гейт не назвал свой TMPDIR'; }
    [[ ! -e "$got" ]] || fail "каталог в памяти остался после гейта: $got"
    # Провал шага не оставляет каталог: его убирает ловушка EXIT.
    rm -f "$seen"
    run 1 "${tmp_env[@]}" FAKE_TMP_EXIT=1 bash "$gt/scripts/gate.sh" --runner local --no-attest
    got=$(cat "$seen")
    [[ "$got" =~ ^$shm/cg- ]] || { cat "$out" >&2; fail "TMPDIR упавшего гейта не каталог в памяти: $got"; }
    [[ ! -e "$got" ]] || fail "каталог в памяти остался после упавшего гейта: $got"
else
    printf 'пропуск: в %s меньше 4 ГБ, каталог в памяти не проверен\n' "$shm"
fi
# Корня нет — обычный /tmp и причина в выводе.
rm -f "$seen"
run 0 "${tmp_env[@]}" CANTERLOT_GATE_SHM="$tmp/no-shm" bash "$gt/scripts/gate.sh" --runner local --no-attest
[[ "$(cat "$seen")" == /tmp ]] || { cat "$out" >&2; fail "без корня в памяти TMPDIR не /tmp: $(cat "$seen")"; }
grep -q 'TMPDIR=/tmp (.*не пишется)' "$out" || { cat "$out" >&2; fail 'нет причины перехода на /tmp'; }
[[ ! -e "$tmp/no-shm" ]] || fail 'гейт создал отсутствующий корень'
# CANTERLOT_GATE_TMPDIR перекрывает выбор и не трогается при уборке.
mkdir -p "$tmp/explicit-tmp"
rm -f "$seen"
run 0 "${tmp_env[@]}" CANTERLOT_GATE_TMPDIR="$tmp/explicit-tmp" bash "$gt/scripts/gate.sh" --runner local --no-attest
[[ "$(cat "$seen")" == "$tmp/explicit-tmp" ]] || fail "CANTERLOT_GATE_TMPDIR не перекрыл выбор: $(cat "$seen")"
[[ -d "$tmp/explicit-tmp" ]] || fail 'гейт удалил каталог из CANTERLOT_GATE_TMPDIR'
# noexec и нехватка места проверяются на настоящем tmpfs в отдельном пространстве монтирования.
if unshare -rm true 2>/dev/null; then
    mkdir -p "$tmp/shm-noexec" "$tmp/shm-small"
    # shellcheck disable=SC2016 # раскрывается во внутреннем bash
    tmp_ns='
set -u
mount -t tmpfs -o noexec,size=8g tmpfs "$1" || { echo NS_FAILED; exit 0; }
mount -t tmpfs -o size=1m tmpfs "$2" || { echo NS_FAILED; exit 0; }
shift 2
"$@" CANTERLOT_GATE_SHM="$NS_SHM_NOEXEC" bash "$NS_GATE" --runner local --no-attest || echo "RC=$?"
printf "noexec %s\n" "$(cat "$GATE_TMP_SEEN")"
[ -z "$(ls -A "$NS_SHM_NOEXEC")" ] && echo NOEXEC_EMPTY
"$@" CANTERLOT_GATE_SHM="$NS_SHM_SMALL" bash "$NS_GATE" --runner local --no-attest || echo "RC=$?"
printf "small %s\n" "$(cat "$GATE_TMP_SEEN")"
[ -z "$(ls -A "$NS_SHM_SMALL")" ] && echo SMALL_EMPTY
exit 0
'
    run 0 env NS_SHM_NOEXEC="$tmp/shm-noexec" NS_SHM_SMALL="$tmp/shm-small" NS_GATE="$gt/scripts/gate.sh" GATE_TMP_SEEN="$seen" \
        unshare -rm bash -c "$tmp_ns" ns "$tmp/shm-noexec" "$tmp/shm-small" "${tmp_env[@]}"
    if ! grep -q NS_FAILED "$out"; then
        if grep -q '^RC=' "$out"; then cat "$out" >&2; fail 'гейт в пространстве монтирования упал'; fi
        grep -qx 'noexec /tmp' "$out" || { cat "$out" >&2; fail 'на noexec TMPDIR гейта не /tmp'; }
        grep -q 'не даёт запускать файлы' "$out" || { cat "$out" >&2; fail 'нет причины noexec'; }
        grep -qx NOEXEC_EMPTY "$out" || { cat "$out" >&2; fail 'проба noexec оставила каталог'; }
        grep -qx 'small /tmp' "$out" || { cat "$out" >&2; fail 'при нехватке места TMPDIR гейта не /tmp'; }
        grep -q 'свободно .* КБ, нужно не меньше' "$out" || { cat "$out" >&2; fail 'нет причины нехватки места'; }
        grep -qx SMALL_EMPTY "$out" || { cat "$out" >&2; fail 'при нехватке места создан каталог'; }
    fi
else
    printf 'пропуск: unshare -rm недоступен, noexec и нехватка места для TMPDIR гейта не проверены\n'
fi

# --- scripts/gate.sh --runner: гейт на раннере ---
# Подмена canterlot-worker (CANTERLOT_WORKER_BIN) отвечает на `job run` и кладёт
# «собранные» result.txt и state.tsv; настоящих задач, docker и сети нет.
fake_worker="$PWD/scripts/gate/fake-worker"
fake_docker="$PWD/scripts/gate/fake-docker"
export FAKE_WORKER_CALLS="$tmp/worker-calls"
# Гейт на раннере не гоняет локальных шагов: шов сборки выпуска считался бы тестовым швом и помечал
# бы аттестацию test_seams=1, которой здесь быть не должно.
runner_env=(env -u CANTERLOT_GATE_RELEASE_BUILD_NEEDED CANTERLOT_WORKER_BIN="$fake_worker" FAKE_WORKER_OUT="$tmp/worker-out")
reset_worker() {
    : >"$FAKE_WORKER_CALLS"
    rm -rf "$tmp/worker-out"
    mkdir -p "$tmp/worker-out"
}
new_runner_repo() {
    new_gate_repo "$1"
    reset_worker
}

# Успех: ровно одна команда `job run` с зафиксированными аргументами, аттестация
# с runner= из состояния раннера, аренда на VM не берётся.
r1="$tmp/r1"
new_runner_repo "$r1"
r1sha=$(git -C "$r1" rev-parse HEAD)
run 0 "${runner_env[@]}" bash "$r1/scripts/gate.sh" --runner auto
[[ $(grep -c . "$FAKE_WORKER_CALLS") == 1 ]] || { cat "$FAKE_WORKER_CALLS" >&2; fail 'гейт на раннере сделал не один вызов воркера (аренда на VM не нужна)'; }
expected="job run --title Гейт ${r1sha:0:8} --machine auto --lease gate --timeout-minutes 240 --expected-minutes 45 --source $r1@$r1sha --output .gate-out --wait -- scripts/gate/runner-gate.sh $r1sha"
[[ $(cat "$FAKE_WORKER_CALLS") == "$expected" ]] || { cat "$FAKE_WORKER_CALLS" >&2; fail 'команда job run не та, что зафиксирована'; }
att="$r1/.superpowers/gate/$r1sha.ok"
[[ -s "$att" ]] || { cat "$out" >&2; fail 'успешный гейт на раннере не записал аттестацию'; }
grep -qx "sha=$r1sha" "$att" || fail 'аттестация раннера: нет полного sha'
grep -qx 'runner=runner-a' "$att" || fail 'аттестация раннера: нет runner= из отчёта раннера'
for key in started finished duration_s advisories_exit advisories_duration_s npm_ci_exit npm_ci_duration_s check_exit check_duration_s deploy_exit deploy_duration_s web_exit web_duration_s logs; do
    grep -q "^$key=" "$att" || fail "аттестация раннера: нет ключа $key"
done
grep -qx 'check_exit=0' "$att" || fail 'аттестация раннера: check_exit не взят из состояния'
grep -q '^summary=' "$att" || fail 'аттестация раннера: нет строк summary'
if grep -q '^test_seams=' "$att"; then fail 'аттестация раннера помечена тестовыми швами'; fi
for leftover in "$r1/.superpowers/gate/"*.tmp.*; do
    [[ ! -e "$leftover" ]] || fail 'после записи остался временный файл аттестации'
done
# Ровно те ключи, которые release.sh проверяет: все *_exit равны 0 или deploy/stress skipped.
while IFS='=' read -r key value; do
    if [[ $key == *_exit && $value != 0 && $value != skipped ]]; then fail "аттестация раннера: $key=$value"; fi
done <"$att"
grep -qx 'stress_exit=0' "$att" || fail 'аттестация раннера: нет stress_exit из отчёта раннера'

# --stress уходит на раннер вместе с sha.
r1s="$tmp/r1-stress"
new_runner_repo "$r1s"
r1ssha=$(git -C "$r1s" rev-parse HEAD)
run 0 "${runner_env[@]}" bash "$r1s/scripts/gate.sh" --runner auto --stress
grep -qF -- "scripts/gate/runner-gate.sh $r1ssha --stress" "$FAKE_WORKER_CALLS" \
    || { cat "$FAKE_WORKER_CALLS" >&2; fail '--stress не дошёл до runner-gate.sh'; }

# --no-attest: гейт идёт, аттестации нет.
r1b="$tmp/r1b"
new_runner_repo "$r1b"
run 0 "${runner_env[@]}" bash "$r1b/scripts/gate.sh" --runner runner-a --no-attest
[[ ! -e "$r1b/.superpowers/gate/$(git -C "$r1b" rev-parse HEAD).ok" ]] || fail '--no-attest записал аттестацию на раннере'
grep -qF -- '--machine runner-a ' "$FAKE_WORKER_CALLS" || fail 'имя машины не дошло до job run'

# Чужой sha в result.txt, чужой sha в состоянии, упавший шаг, код задачи, нет
# каталога результатов: аттестации нет, причина названа.
fail_cases=(
    "FAKE_WORKER_RESULT_SHA=deadbeef|result.txt"
    "FAKE_WORKER_STATE_SHA=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef|sha"
    "FAKE_WORKER_ADVISORIES=2|advisories_exit"
    "FAKE_WORKER_CHECK=1|check_exit"
    "FAKE_WORKER_SCROLL=skipped|scroll_passed"
    "FAKE_WORKER_TREE=dirty|tree"
    "FAKE_WORKER_CODE=1|код задачи"
    "FAKE_WORKER_NO_OUTPUTS=1|каталог результатов"
)
for case_spec in "${fail_cases[@]}"; do
    var=${case_spec%%|*}
    why=${case_spec#*|}
    rf="$tmp/rf"
    rm -rf "$rf"
    new_runner_repo "$rf"
    run 1 "${runner_env[@]}" "$var" bash "$rf/scripts/gate.sh" --runner auto
    [[ ! -e "$rf/.superpowers/gate/$(git -C "$rf" rev-parse HEAD).ok" ]] || fail "аттестация записана при $var"
    grep -q 'аттестация не пишется' "$out" || { cat "$out" >&2; fail "нет сообщения об отказе в аттестации при $var"; }
    grep -qF -- "$why" "$out" || { cat "$out" >&2; fail "в отказе при $var не названа причина «$why»"; }
done

# HEAD сместился или дерево стало грязным за прогон: аттестации нет.
rd="$tmp/rd"
new_runner_repo "$rd"
run 1 "${runner_env[@]}" FAKE_WORKER_DIRTY="$rd" bash "$rd/scripts/gate.sh" --runner auto
[[ ! -e "$rd/.superpowers/gate/$(git -C "$rd" rev-parse HEAD).ok" ]] || fail 'аттестация записана при грязном дереве'
grep -q 'грязной' "$out" || { cat "$out" >&2; fail 'нет отказа из-за грязного дерева после прогона'; }
rm -f "$rd/stray"
rm -rf "$rd" && new_runner_repo "$rd"
rd_before=$(git -C "$rd" rev-parse HEAD)
run 1 "${runner_env[@]}" FAKE_WORKER_COMMIT="$rd" bash "$rd/scripts/gate.sh" --runner auto
[[ ! -e "$rd/.superpowers/gate/$rd_before.ok" && ! -e "$rd/.superpowers/gate/$(git -C "$rd" rev-parse HEAD).ok" ]] \
    || fail 'аттестация записана после смещения HEAD'
grep -q 'HEAD сместился' "$out" || { cat "$out" >&2; fail 'нет отказа из-за смещения HEAD'; }

# Грязное дерево не отправляется на раннер, даже с --no-attest.
rg="$tmp/rg-dirty"
new_runner_repo "$rg"
: >"$rg/stray"
run 1 "${runner_env[@]}" bash "$rg/scripts/gate.sh" --runner auto
grep -q 'грязная' "$out" || { cat "$out" >&2; fail 'грязное дерево на раннере не отказано'; }
run 1 "${runner_env[@]}" bash "$rg/scripts/gate.sh" --runner auto --no-attest
[[ ! -s "$FAKE_WORKER_CALLS" ]] || fail 'грязное дерево дошло до воркера'

# --rerun-failed на раннере не поддерживается (v1).
run 2 "${runner_env[@]}" bash "$r1/scripts/gate.sh" --runner x --rerun-failed
grep -q 'rerun-failed.*runner' "$out" || { cat "$out" >&2; fail 'нет понятного отказа для --rerun-failed с --runner'; }
[[ ! -s "$FAKE_WORKER_CALLS" ]] || fail '--rerun-failed с --runner дошёл до воркера'
run 2 bash "$r1/scripts/gate.sh" --runner

# --runner local — прежнее поведение: аренда, а не job run.
rl="$tmp/rl"
new_gate_repo "$rl"
run 0 env CANTERLOT_LEASE_DRY=1 bash "$rl/scripts/gate.sh" --runner local
grep -q 'kind=gate' "$out" || { cat "$out" >&2; fail '--runner local не дошёл до аренды'; }

# --- --runner prefer: доступный раннер, иначе эта машина ---
# Фикстура конфига с нейтральными именами; проба идёт через шов, без сети.
cat >"$tmp/worker-prefer.toml" <<'EOF'
[[runners.ssh]]
machine = "build-host"
ssh = "build-host-ssh"

[[runners.ssh]]
machine = "runner-a"
ssh = "runner-a-ssh"
EOF
prefer_env=("${runner_env[@]}" CANTERLOT_WORKER_CONFIG="$tmp/worker-prefer.toml")

# Первая доступная запись уходит на раннер: ровно одна задача, без метки ядра.
p1="$tmp/p1"
new_runner_repo "$p1"
run 0 "${prefer_env[@]}" CANTERLOT_GATE_RUNNER_PROBE=true bash "$p1/scripts/gate.sh" --runner prefer
[[ $(grep -c . "$FAKE_WORKER_CALLS") == 1 ]] || fail 'prefer: не один вызов воркера'
grep -qF -- '--machine build-host ' "$FAKE_WORKER_CALLS" \
    || { cat "$FAKE_WORKER_CALLS" >&2; fail 'prefer: доступный раннер не получил машину'; }
if grep -q -- '--labels' "$FAKE_WORKER_CALLS"; then fail 'prefer: задача на раннере требует метку ядра'; fi
grep -q 'раннер build-host доступен' "$out" || { cat "$out" >&2; fail 'prefer: нет сообщения о выборе раннера'; }

# Ни один раннер не доступен: prefer идёт локально, воркера не вызывает.
p2="$tmp/p2"
new_gate_repo "$p2"
: >"$FAKE_WORKER_CALLS"
run 0 env CANTERLOT_WORKER_CONFIG="$tmp/worker-prefer.toml" CANTERLOT_GATE_RUNNER_PROBE=false \
    CANTERLOT_LEASE_DRY=1 bash "$p2/scripts/gate.sh"
grep -q 'раннеров нет или они недоступны' "$out" || { cat "$out" >&2; fail 'prefer: нет сообщения о переходе на эту машину'; }
grep -q 'kind=gate' "$out" || { cat "$out" >&2; fail 'prefer без доступного раннера не дошёл до аренды'; }
[[ ! -s "$FAKE_WORKER_CALLS" ]] || fail 'prefer без доступного раннера вызвал воркера'

# prefer + --rerun-failed: без локального состояния — полный гейт через prefer.
p3="$tmp/p3"
new_runner_repo "$p3"
run 0 "${prefer_env[@]}" CANTERLOT_GATE_RUNNER_PROBE=true bash "$p3/scripts/gate.sh" --rerun-failed
grep -q 'локального состояния этого коммита нет' "$out" \
    || { cat "$out" >&2; fail 'нет сообщения о полном гейте через prefer'; }
[[ $(grep -c . "$FAKE_WORKER_CALLS") == 1 ]] || fail 'полный гейт через prefer: не один вызов воркера'
grep -qF -- '--machine build-host ' "$FAKE_WORKER_CALLS" || fail 'полный гейт через prefer: не на выбранном раннере'
att="$p3/.superpowers/gate/$(git -C "$p3" rev-parse HEAD).ok"
if grep -q '^rerun_of=' "$att"; then fail 'полный гейт через prefer записал rerun_of'; fi

# С локальным состоянием — перезапуск только упавших тестов на этой машине, даже
# если prefer нашёл бы доступный раннер.
p4="$tmp/p4"
new_gate_repo "$p4"
run 1 "${rerun_env[@]}" FAKE_CHECK_FAIL=mod::flaky \
    CANTERLOT_WORKER_CONFIG="$tmp/worker.toml" bash "$p4/scripts/gate.sh" --no-attest
: >"$GATE_FAKE_CALLS"
: >"$FAKE_WORKER_CALLS"
run 0 "${rerun_env[@]}" FAKE_CHECK_FAIL=none CANTERLOT_WORKER_CONFIG="$tmp/worker-prefer.toml" \
    CANTERLOT_GATE_RUNNER_PROBE=true bash "$p4/scripts/gate.sh" --rerun-failed --no-attest
grep -q 'есть локальное состояние этого коммита' "$out" \
    || { cat "$out" >&2; fail 'prefer: нет сообщения о локальном перезапуске'; }
grep -qF 'check tests [' "$GATE_FAKE_CALLS" || fail 'prefer: локальный перезапуск не перезапустил упавший тест'
[[ ! -s "$FAKE_WORKER_CALLS" ]] || fail 'prefer: перезапуск с локальным состоянием ушёл на раннер'

# Прерывание: гейт не оставляет задачу молча, называет её и способ отмены.
rt="$tmp/rt"
new_runner_repo "$rt"
pidfile="$tmp/worker.pid"
rm -f "$pidfile"
"${runner_env[@]}" FAKE_WORKER_PIDFILE="$pidfile" bash "$rt/scripts/gate.sh" --runner auto >"$out" 2>&1 &
gate_pid=$!
for _ in $(seq 1 100); do
    grep -q 'accepted' "$out" 2>/dev/null && [[ -s "$pidfile" ]] && break
    sleep 0.1
done
[[ -s "$pidfile" ]] || { cat "$out" >&2; fail 'прерывание: задача не стартовала'; }
kill -TERM "$(cat "$pidfile")" "$gate_pid"
gate_rc=0
wait "$gate_pid" || gate_rc=$?
[[ "$gate_rc" == 143 || "$gate_rc" == 130 ]] || { cat "$out" >&2; fail "прерывание: код $gate_rc"; }
grep -q '00000000-0000-4000-8000-000000000001' "$out" || { cat "$out" >&2; fail 'прерывание: не назван идентификатор задачи'; }
grep -q 'продолжает работать' "$out" || { cat "$out" >&2; fail 'прерывание: нет предупреждения, что задача продолжает работать'; }
[[ ! -e "$rt/.superpowers/gate/$(git -C "$rt" rev-parse HEAD).ok" ]] || fail 'прерванный гейт записал аттестацию'

# --- scripts/gate.sh --from-job: аттестация по собранным результатам задачи job_run ---
# «Каталог результатов воркера» — <data_dir>/job-outputs/<id> во временном каталоге;
# data_dir берётся из фикстуры конфига, настоящий конфиг и воркер не читаются.
job_id=00000000-0000-4000-8000-0000000000aa
job_data="$tmp/job-data"
printf 'data_dir = "%s"\n' "$job_data" >"$tmp/worker-job.toml"
job_env=(env -u CANTERLOT_GATE_RELEASE_BUILD_NEEDED CANTERLOT_WORKER_CONFIG="$tmp/worker-job.toml" CANTERLOT_WORKER_BIN=/nonexistent/canterlot-worker)
# put_job_outputs <корень job-outputs> <sha>: зелёный результат раннера для этого sha.
put_job_outputs() {
    local out_dir="$1/$job_id/.gate-out" sha=$2
    rm -rf "$tmp/job-data" "$tmp/job-override"
    mkdir -p "$out_dir"
    printf '%s npm=0 check=0 7s stress=skipped 0s deploy=skipped 0s web=0 9s\n' "${sha:0:8}" >"$out_dir/result.txt"
    {
        printf 'started\t2026-01-01T10:00:00Z\n'
        printf 'schema\t1\nsha\t%s\ntree\tclean\nseams\t0\n' "$sha"
        printf 'finished\t2026-01-01T10:04:30Z\ncompleted\t1\n'
        printf 'advisories_exit\t0\nadvisories_duration_s\t2\n'
        printf 'npm_ci_exit\t0\nnpm_ci_duration_s\t5\n'
        printf 'check_exit\t0\ncheck_duration_s\t7\n'
        printf 'stress_exit\tskipped\nstress_duration_s\t0\n'
        printf 'deploy_exit\tskipped\ndeploy_duration_s\t0\n'
        printf 'web_exit\t0\nweb_duration_s\t9\nweb_failed\tok\n'
        printf 'scroll_passed\t%s\n' "$SCROLL_CASES"
        printf 'runner\trunner-a\n'
    } >"$out_dir/state.tsv"
    printf 'scroll_passed=%s\n' "$SCROLL_CASES" >"$out_dir/web.log"
    printf 'лог\n' >"$out_dir/gate.log"
}
fj="$tmp/fj"
new_gate_repo "$fj"
fjsha=$(git -C "$fj" rev-parse HEAD)
fjatt="$fj/.superpowers/gate/$fjsha.ok"
fjout="$job_data/job-outputs"
fj_gate=("${job_env[@]}" bash "$fj/scripts/gate.sh" --from-job "$job_id")

# Зелёный результат: аттестация называет задачу и раннер, release.sh её принимает, аренда и
# воркер не нужны, логи задачи копируются рядом (каталог результатов воркер со временем убирает).
put_job_outputs "$fjout" "$fjsha"
run 0 "${fj_gate[@]}"
[[ -s "$fjatt" ]] || { cat "$out" >&2; fail '--from-job не записал аттестацию'; }
for line in "sha=$fjsha" source=job "job=$job_id" "scroll_passed=$SCROLL_CASES" runner=runner-a advisories_exit=0 check_exit=0 web_exit=0 \
    deploy_exit=skipped stress_exit=skipped duration_s=270 started=2026-01-01T10:00:00Z \
    finished=2026-01-01T10:04:30Z; do
    grep -qxF -- "$line" "$fjatt" || { cat "$fjatt" >&2; fail "аттестация --from-job: нет строки $line"; }
done
grep -q '^summary=' "$fjatt" || fail 'аттестация --from-job: нет строк summary'
if grep -q '^test_seams=' "$fjatt"; then fail 'аттестация --from-job помечена тестовыми швами'; fi
while IFS='=' read -r key value; do
    if [[ $key == test_seams || $key == *_seam* ]]; then fail "аттестация --from-job: шов $key"; fi
    if [[ $key == *_exit && $value != 0 && $value != skipped ]]; then fail "аттестация --from-job: $key=$value"; fi
done <"$fjatt"
[[ -f "$fj/.superpowers/gate/${fjsha:0:8}/runner/gate.log" ]] || fail '--from-job не скопировал логи задачи'

# Отказы: каждая порча зелёного результата называет причину и не даёт аттестации.
# Порча — команда в каталоге .gate-out задачи.
# shellcheck disable=SC2016 # переменные раскрываются внутри bash -c
job_cases=(
    'sed -i "1s/^[0-9a-f]*/deadbeef/" result.txt|result.txt'
    'sed -i "s/^sha\t.*/sha\tdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef/" state.tsv|sha в state.tsv'
    'sed -i "s/^completed\t1/completed\t0/" state.tsv|не завершён'
    'sed -i "/^completed\t/d" state.tsv|не завершён'
    'sed -i "s/^schema\t1/schema\t2/" state.tsv|неизвестный формат'
    'sed -i "s/^tree\tclean/tree\tdirty/" state.tsv|tree'
    'sed -i "/^tree\t/d" state.tsv|tree'
    'sed -i "s/^seams\t0/seams\t1/" state.tsv|швы'
    'sed -i "/^seams\t/d" state.tsv|швы'
    'sed -i "s/^npm_ci_exit\t0/npm_ci_exit\t1/" state.tsv|npm_ci_exit=1'
    'sed -i "s/^npm_ci_exit\t0/npm_ci_exit\tskipped/" state.tsv|npm_ci_exit=skipped'
    'printf "advisories_exit\t1\n" >>state.tsv|advisories_exit'
    'sed -i "/^advisories_exit/d" state.tsv|advisories_exit'
    'sed -i "s/^advisories_exit\t0/advisories_exit\t2/" state.tsv|advisories_exit=2'
    'sed -i "s/^check_exit\t0/check_exit\t100/" state.tsv|check_exit=100'
    'sed -i "s/^stress_exit\t.*/stress_exit\t1/" state.tsv|stress_exit=1'
    'sed -i "s/^deploy_exit\t.*/deploy_exit\t1/" state.tsv|deploy_exit=1'
    'sed -i "/^web_exit\t/d" state.tsv|web_exit=нет'
    'sed -i "/^scroll_passed/d" state.tsv|scroll_passed'
    'sed -i "s/^scroll_passed.*/scroll_passed\treturn-wheel/" state.tsv|scroll_passed'
    'printf "scroll_passed\tskipped\n" >>state.tsv|scroll_passed'
    'sed -i "s/web=0/web=1/" result.txt|scroll_passed'
    'sed -i "s/^web_failed.*/web_failed\tother/" state.tsv|scroll_passed'
    'printf "scroll_passed=failed\n" >>web.log|scroll_passed'
    'rm web.log|scroll_passed'
    'sed -i "/^runner\t/d" state.tsv|имени раннера'
    'sed -i "/^started\t/d" state.tsv|started'
    'rm state.tsv|state.tsv'
    'rm result.txt|result.txt'
    'mv state.tsv ../real-state && ln -s ../real-state state.tsv|ссылка'
    'cd .. && mv .gate-out real && ln -s real .gate-out|ссылка'
    'cd .. && rm -rf .gate-out|.gate-out'
)
for case_spec in "${job_cases[@]}"; do
    spoil=${case_spec%|*}
    why=${case_spec##*|}
    put_job_outputs "$fjout" "$fjsha"
    rm -f "$fjatt"
    (cd "$fjout/$job_id/.gate-out" && bash -c "$spoil")
    run 1 "${fj_gate[@]}"
    [[ ! -e "$fjatt" ]] || fail "--from-job: аттестация записана после порчи: $spoil"
    grep -q 'аттестация не пишется' "$out" || { cat "$out" >&2; fail "--from-job: нет отказа после порчи: $spoil"; }
    grep -qF -- "$why" "$out" || { cat "$out" >&2; fail "--from-job: после порчи «$spoil» не названа причина «$why»"; }
done

# Каталога задачи нет (задача ещё идёт, чужой идентификатор или результаты уже убраны).
rm -rf "$tmp/job-data"
rm -f "$fjatt"
run 1 "${fj_gate[@]}"
grep -q 'нет каталога результатов' "$out" || { cat "$out" >&2; fail '--from-job: нет отказа без каталога результатов'; }
[[ ! -e "$fjatt" ]] || fail '--from-job без каталога результатов записал аттестацию'

# Идентификатор задачи — только UUID: путём вроде ../.. из каталога результатов не выйти.
put_job_outputs "$fjout" "$fjsha"
run 2 "${job_env[@]}" bash "$fj/scripts/gate.sh" --from-job "../job-outputs/$job_id"
grep -q 'идентификатор' "$out" || { cat "$out" >&2; fail '--from-job принял путь вместо идентификатора'; }

# state.tsv, написанный руками в рабочей копии, не принимается: по умолчанию туда не смотрят,
# а каталог внутри рабочей копии отвергается и через --job-outputs, и через data_dir конфига.
rm -rf "$tmp/job-data"
mkdir -p "$fj/.superpowers/forged"
put_job_outputs "$tmp/job-override" "$fjsha"
cp -a "$tmp/job-override/." "$fj/.superpowers/forged/job-outputs"
mkdir -p "$fj/.gate-out"
cp -a "$tmp/job-override/$job_id/.gate-out/." "$fj/.gate-out/"
printf '.gate-out/\n' >>"$fj/.git/info/exclude"
run 1 "${fj_gate[@]}"
grep -q 'нет каталога результатов' "$out" || { cat "$out" >&2; fail '--from-job взял файлы из рабочей копии'; }
run 1 "${job_env[@]}" bash "$fj/scripts/gate.sh" --from-job "$job_id" --job-outputs "$fj/.superpowers/forged/job-outputs"
grep -q 'внутри рабочей копии' "$out" || { cat "$out" >&2; fail '--job-outputs внутри рабочей копии принят'; }
printf 'data_dir = "%s"\n' "$fj/.superpowers/forged" >"$tmp/worker-forged.toml"
run 1 env CANTERLOT_WORKER_CONFIG="$tmp/worker-forged.toml" bash "$fj/scripts/gate.sh" --from-job "$job_id"
grep -q 'внутри рабочей копии' "$out" || { cat "$out" >&2; fail 'data_dir внутри рабочей копии принят'; }
[[ ! -e "$fjatt" ]] || fail 'аттестация записана по файлам из рабочей копии'

# --job-outputs — шов тестов: аттестация пишется, но помечена test_seams=1, release.sh её отвергнет.
put_job_outputs "$tmp/job-override" "$fjsha"
run 0 "${job_env[@]}" bash "$fj/scripts/gate.sh" --from-job="$job_id" --job-outputs="$tmp/job-override"
grep -qx 'test_seams=1' "$fjatt" || { cat "$fjatt" >&2; fail '--job-outputs не пометил аттестацию test_seams=1'; }
rm -f "$fjatt"

# Без конфига воркера, без data_dir или с битым конфигом — понятный отказ.
put_job_outputs "$fjout" "$fjsha"
run 1 env CANTERLOT_WORKER_CONFIG="$tmp/no-such.toml" bash "$fj/scripts/gate.sh" --from-job "$job_id"
grep -q 'конфиг' "$out" || { cat "$out" >&2; fail 'нет отказа без конфига воркера'; }
printf 'data_dir = [\n' >"$tmp/worker-broken.toml"
run 1 env CANTERLOT_WORKER_CONFIG="$tmp/worker-broken.toml" bash "$fj/scripts/gate.sh" --from-job "$job_id"
grep -q 'data_dir' "$out" || { cat "$out" >&2; fail 'нет отказа для битого конфига воркера'; }
[[ ! -e "$fjatt" ]] || fail 'аттестация записана без data_dir'

# Грязная рабочая копия и результат прежнего коммита.
: >"$fj/stray"
run 1 "${fj_gate[@]}"
grep -q 'грязная' "$out" || { cat "$out" >&2; fail '--from-job: нет отказа для грязной копии'; }
rm -f "$fj/stray"
git -C "$fj" commit -q --allow-empty -m next
run 1 "${fj_gate[@]}"
grep -q 'result.txt называет коммит' "$out" || { cat "$out" >&2; fail '--from-job принял результат прежнего коммита'; }
[[ ! -e "$fjatt" && ! -e "$fj/.superpowers/gate/$(git -C "$fj" rev-parse HEAD).ok" ]] \
    || fail '--from-job: аттестация при грязной копии или чужом коммите'

# --from-job не сочетается с ключами прогона, а --job-outputs без него бессмыслен.
for extra in --rerun-failed --stress --no-attest '--runner local'; do
    # shellcheck disable=SC2086 # «--runner local» — два аргумента
    run 2 "${fj_gate[@]}" $extra
    grep -q -- '--from-job' "$out" || { cat "$out" >&2; fail "нет понятного отказа --from-job с $extra"; }
done
run 2 "${job_env[@]}" bash "$fj/scripts/gate.sh" --job-outputs "$tmp/job-override"
run 2 "${job_env[@]}" bash "$fj/scripts/gate.sh" --from-job

# --- scripts/gate/runner-gate.sh: на раннере, в подготовленной рабочей копии ---
export FAKE_DOCKER_CALLS="$tmp/docker-calls"
# Рабочая копия раннера — связанный worktree bare-репозитория, как её готовит
# носитель (<корень>/repos/<домен>/<ключ>.git и <корень>/jobs/<домен>/<задача>): её
# .git — файл, указывающий в общий каталог git вне рабочей копии.
new_runner_worktree() {
    local root=$1 seed dir bare
    seed="$root/seed"
    dir="$root/jobs/personal/job1"
    bare="$root/repos/personal/key.git"
    mkdir -p "$seed/scripts/gate" "$seed/scripts/deploy" "$seed/docker/gate" "$seed/web" "$root/repos/personal" "$root/jobs/personal"
    cp scripts/gate/runner-gate.sh scripts/gate/in-container.sh "$seed/scripts/gate/"
    cp scripts/deploy/traps.sh "$seed/scripts/deploy/"
    printf 'FROM scratch\n' >"$seed/docker/gate/Dockerfile"
    printf '[toolchain]\nchannel = "1.99.1"\n' >"$seed/rust-toolchain.toml"
    (
        cd "$seed"
        git init -q
        git config user.email gate@example.invalid
        git config user.name gate
        git config commit.gpgsign false
        printf '.gate-out/\n' >.gitignore
        git add .
        git commit -qm init
    )
    git clone -q --bare "$seed" "$bare"
    git -C "$bare" worktree add -q --detach "$dir" "$(git -C "$seed" rev-parse HEAD)"
    : >"$FAKE_DOCKER_CALLS"
}
# Видит ли контейнер git рабочей копии? Её .git — файл с путём вне рабочей копии, а
# внутри контейнера git читает его по тому же пути: каждый из каталогов (gitdir и общий
# каталог) должен лежать под монтированием, у которого путь в контейнере равен пути на
# хосте. Без этого `git -C /src rev-parse HEAD` в контейнере падает.
assert_git_mounted() {
    local line=$1 wt=$2 what=$3 gitdir common dir ok mount host cont mounts
    mapfile -t mounts < <(grep -oE -- '-v [^ ]+' <<<"$line" | cut -d' ' -f2)
    gitdir=$(sed -n 's/^gitdir: //p' "$wt/.git")
    [[ -n "$gitdir" && -d "$gitdir" ]] || fail "$what: у $wt нет связанного gitdir"
    common=$(cd "$gitdir" && cd "$(cat commondir)" && pwd -P)
    for dir in "$gitdir" "$common"; do
        ok=0
        for mount in "${mounts[@]}"; do
            host=${mount%%:*}
            cont=${mount#*:}
            cont=${cont%%:*}
            if [[ "$host" == "$cont" && ( "$dir" == "$host" || "$dir" == "$host"/* ) ]]; then ok=1; fi
        done
        ((ok)) || fail "$what: каталог git $dir не смонтирован в контейнер по своему пути: $line"
    done
}
rg_env=(env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u NO_PROXY \
    -u http_proxy -u https_proxy -u all_proxy -u no_proxy CANTERLOT_DOCKER="$fake_docker")

# Без worker.toml в корне раннера скрипт отказывает до docker.
rr="$tmp/runner-root"
new_runner_worktree "$rr"
rwt="$rr/jobs/personal/job1"
rsha=$(git -C "$rwt" rev-parse HEAD)
run 1 "${rg_env[@]}" bash "$rwt/scripts/gate/runner-gate.sh" "$rsha"
grep -q 'worker.toml' "$out" || { cat "$out" >&2; fail 'runner-gate: нет отказа без worker.toml'; }
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-gate: docker вызван без worker.toml'

# Рабочая копия не в <корень>/jobs/<домен>/<задача>: корень не найти.
mkdir -p "$tmp/not-a-runner"
cp -a "$rwt" "$tmp/not-a-runner/wt"
run 1 "${rg_env[@]}" bash "$tmp/not-a-runner/wt/scripts/gate/runner-gate.sh" "$rsha"
grep -q 'корень раннера' "$out" || { cat "$out" >&2; fail 'runner-gate: нет отказа вне <корень>/jobs/<домен>/<задача>'; }

# Другой sha, чем у HEAD: отказ до docker.
: >"$rr/worker.toml"
run 1 "${rg_env[@]}" bash "$rwt/scripts/gate/runner-gate.sh" "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
grep -q 'не совпадает' "$out" || { cat "$out" >&2; fail 'runner-gate: нет отказа для чужого sha'; }
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-gate: docker вызван при несовпадении sha'
run 2 "${rg_env[@]}" bash "$rwt/scripts/gate/runner-gate.sh"
run 1 "${rg_env[@]}" bash "$rwt/scripts/gate/runner-gate.sh" "not-a-sha"

# Успешный запуск: образ уже есть, контейнер именован, лимиты и кэши под корнем
# раннера, результат в ./.gate-out с именем раннера.
export FAKE_DOCKER_WRITE=1
run 0 "${rg_env[@]}" CANTERLOT_RUNNER_NAME=runner-a bash "$rwt/scripts/gate/runner-gate.sh" "$rsha"
run_line=$(grep '^create ' "$FAKE_DOCKER_CALLS") || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-gate: нет docker create'; }
grep -q -- "--name canterlot-gate-${rsha:0:12}-[0-9a-f]\{8\} " <<<"$run_line" || fail "runner-gate: нет имени canterlot-gate-<sha12>-<случайное>: $run_line"
grep -q -- '--cpus [0-9]' <<<"$run_line" || fail 'runner-gate: нет --cpus'
grep -q -- '--memory [0-9]\+m' <<<"$run_line" || fail 'runner-gate: нет --memory'
for cache in cargo target npm; do
    grep -qF -- "-v $rr/cache/$cache:" <<<"$run_line" || fail "runner-gate: кэш $cache не под корнем раннера"
done
assert_git_mounted "$run_line" "$rwt" 'runner-gate'
grep -qF -- "-v $rwt/.gate-out:/out" <<<"$run_line" || fail 'runner-gate: результат не в ./.gate-out'
grep -qF -- "-v $rwt/scripts/gate/in-container.sh:/build/in-container.sh:ro" <<<"$run_line" || fail 'runner-gate: in-container.sh не из этой рабочей копии'
grep -qE -- "canterlot-gate:[0-9a-f]{12} bash /build/in-container.sh --src /src --out /out --sha ${rsha:0:12}" <<<"$run_line" \
    || fail "runner-gate: не та команда в контейнере: $run_line"
grep -qF -- ' -e CANTERLOT_GATE_CONTAINER=1 ' <<<"$run_line" || fail "runner-gate: контейнер не получил метку CANTERLOT_GATE_CONTAINER: $run_line"
grep -qF -- ' -e CARGO_HOME=/cache/cargo ' <<<"$run_line" || fail "runner-gate: контейнер не получил CARGO_HOME=/cache/cargo (кэш инструментов гейта): $run_line"
# /tmp контейнера — свой tmpfs с exec и явным размером, а не каталог хоста.
grep -qE '^tmpfs /tmp:exec,size=[0-9]+[kmg]$' "$FAKE_DOCKER_CALLS" \
    || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-gate: /tmp не tmpfs с exec и размером'; }
if grep -q '^tmp ' "$FAKE_DOCKER_CALLS"; then fail 'runner-gate: на /tmp смонтирован каталог хоста'; fi
if grep -q '^build ' "$FAKE_DOCKER_CALLS"; then fail 'runner-gate: образ пересобран, хотя он есть'; fi
grep -qx 'runner	runner-a' "$rwt/.gate-out/state.tsv" || fail 'runner-gate: имя раннера не дописано в state.tsv'
[[ -s "$rwt/.gate-out/result.txt" ]] || fail 'runner-gate: нет result.txt в .gate-out'
# Контейнер сначала создаётся и только потом запускается; идентификатор из `create` в лог
# задачи не попадает, а отработавший контейнер уходит сам (--rm).
grep -q -- '^create --rm --init --name ' "$FAKE_DOCKER_CALLS" || fail 'runner-gate: create без --rm и --init'
name=$(sed -n 's/^create .*--name \([^ ]*\) .*/\1/p' "$FAKE_DOCKER_CALLS")
grep -qx "start --attach $name" "$FAKE_DOCKER_CALLS" \
    || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-gate: созданный контейнер не запущен по имени'; }
if grep -q 'fake-container-id' "$out"; then fail 'runner-gate: идентификатор контейнера попал в вывод'; fi
[[ -z "$(ls -A "$FAKE_DOCKER_CALLS.state/containers")" ]] || fail 'runner-gate: после гейта остался контейнер'

# Контейнер не создался: код docker проходит наружу, запускать нечего.
rm -rf "$rwt/.gate-out"
: >"$FAKE_DOCKER_CALLS"
run 125 "${rg_env[@]}" FAKE_DOCKER_CREATE_RC=125 bash "$rwt/scripts/gate/runner-gate.sh" "$rsha"
if grep -q '^start ' "$FAKE_DOCKER_CALLS"; then fail 'runner-gate: запуск после неудачного create'; fi

# --stress передаётся контейнеру и дальше в scripts/gate.sh.
rm -rf "$rwt/.gate-out"
: >"$FAKE_DOCKER_CALLS"
run 0 "${rg_env[@]}" CANTERLOT_RUNNER_NAME=runner-a bash "$rwt/scripts/gate/runner-gate.sh" "$rsha" --stress
run_line=$(grep '^create ' "$FAKE_DOCKER_CALLS") || fail 'runner-gate --stress: нет docker create'
grep -qF -- "--sha ${rsha:0:12} --stress" <<<"$run_line" || fail 'runner-gate: --stress не дошёл до in-container.sh'

# Образа нет: он собирается из Dockerfile ЭТОЙ рабочей копии с версиями из неё.
rm -rf "$rwt/.gate-out"
: >"$FAKE_DOCKER_CALLS"
run 0 "${rg_env[@]}" FAKE_DOCKER_IMAGE_RC=1 bash "$rwt/scripts/gate/runner-gate.sh" "$rsha"
build_line=$(grep '^build ' "$FAKE_DOCKER_CALLS") || fail 'runner-gate: образ не собран'
grep -qF -- "-f $rwt/docker/gate/Dockerfile" <<<"$build_line" || fail "runner-gate: Dockerfile не из этой рабочей копии: $build_line"
image_tag=$(cat "$rwt/docker/gate/Dockerfile" "$rwt/rust-toolchain.toml" | sha256sum | cut -c1-12)
grep -qF -- "-t canterlot-gate:$image_tag " <<<"$build_line" || fail 'тег раннера не учитывает Dockerfile'
grep -qF -- 'RUST_VERSION=1.99.1' <<<"$build_line" || fail 'runner-gate: нет версии Rust из rust-toolchain.toml'
# Без прокси сетевые аргументы docker не меняются.
if grep -q -- '--network host' <<<"$build_line"; then fail 'runner-gate: без прокси сборка получила хостовую сеть'; fi
run_line=$(grep '^create ' "$FAKE_DOCKER_CALLS") || fail 'runner-gate: нет docker create'
if grep -q -- '--network host' <<<"$run_line"; then fail 'runner-gate: без прокси контейнер получил хостовую сеть'; fi
if grep -qE -- '(^| )-e [A-Za-z_]*PROXY=' <<<"$run_line"; then fail 'runner-gate: без прокси контейнер получил переменные прокси'; fi
if grep -q -- '--build-arg [A-Za-z_]*PROXY=' <<<"$build_line"; then fail 'runner-gate: без прокси сборка получила переменные прокси'; fi

# Прокси облачного раннера: cloud-init кладёт SOCKS5 на loopback машины, поэтому и сборка,
# и контейнер идут в хостовой сети и получают те же переменные. Сборка заодно проверяет
# каждый set-вариант восьми имён.
rm -rf "$rwt/.gate-out"
: >"$FAKE_DOCKER_CALLS"
proxy_env=(env CANTERLOT_DOCKER="$fake_docker"
    "HTTP_PROXY=socks5h://127.0.0.1:1080" "HTTPS_PROXY=socks5h://127.0.0.1:1080"
    "ALL_PROXY=socks5h://127.0.0.1:1080" "NO_PROXY=localhost,127.0.0.1"
    "http_proxy=socks5h://127.0.0.1:1080" "https_proxy=socks5h://127.0.0.1:1080"
    "all_proxy=socks5h://127.0.0.1:1080" "no_proxy=localhost,127.0.0.1")
run 0 "${proxy_env[@]}" FAKE_DOCKER_IMAGE_RC=1 bash "$rwt/scripts/gate/runner-gate.sh" "$rsha"
build_line=$(grep '^build ' "$FAKE_DOCKER_CALLS") || fail 'runner-gate: с прокси образ не собран'
grep -q -- '--network host' <<<"$build_line" || fail 'runner-gate: с прокси сборка без хостовой сети'
run_line=$(grep '^create ' "$FAKE_DOCKER_CALLS") || fail 'runner-gate: с прокси нет docker create'
grep -q -- '--network host' <<<"$run_line" || fail 'runner-gate: с прокси контейнер без хостовой сети'
for name in HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY http_proxy https_proxy all_proxy no_proxy; do
    grep -qE -- "(^| )--build-arg $name=[^ ]+" <<<"$build_line" \
        || fail "runner-gate: с прокси сборка без --build-arg $name"
    grep -qE -- "(^| )-e $name=[^ ]+" <<<"$run_line" \
        || fail "runner-gate: с прокси контейнер без -e $name"
done

# Код гейта проходит наружу; без state.tsv и result.txt — провал даже при коде 0.
rm -rf "$rwt/.gate-out"
run 3 "${rg_env[@]}" FAKE_DOCKER_RUN_RC=3 bash "$rwt/scripts/gate/runner-gate.sh" "$rsha"
rm -rf "$rwt/.gate-out"
unset FAKE_DOCKER_WRITE
run 1 "${rg_env[@]}" bash "$rwt/scripts/gate/runner-gate.sh" "$rsha"
grep -q 'result.txt' "$out" || { cat "$out" >&2; fail 'runner-gate: не сказал, что результата нет'; }

# TERM: контейнер убирается по имени.
rm -rf "$rwt/.gate-out"
: >"$FAKE_DOCKER_CALLS"
dpid="$tmp/docker.pid"
rm -f "$dpid"
"${rg_env[@]}" FAKE_DOCKER_PIDFILE="$dpid" bash "$rwt/scripts/gate/runner-gate.sh" "$rsha" >"$out" 2>&1 &
rg_pid=$!
for _ in $(seq 1 100); do
    [[ -s "$dpid" ]] && break
    sleep 0.1
done
[[ -s "$dpid" ]] || { cat "$out" >&2; fail 'runner-gate: контейнер не стартовал'; }
kill -TERM "$rg_pid"
rg_rc=0
wait "$rg_pid" || rg_rc=$?
[[ "$rg_rc" == 143 ]] || { cat "$out" >&2; fail "runner-gate: код после TERM $rg_rc"; }
name=$(sed -n 's/^create .*--name \(canterlot-gate-[0-9a-f]*-[0-9a-f]*\) .*/\1/p' "$FAKE_DOCKER_CALLS")
[[ -n "$name" ]] || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-gate: не нашли имя контейнера в docker create'; }
grep -qx "rm -f $name" "$FAKE_DOCKER_CALLS" || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-gate: TERM не убрал контейнер по имени'; }

# Сигнал, ждущий обработки, пока bash 5.2 разбирает $(...): без хвоста ловушки
# (scripts/deploy/traps.sh) обработчик не выполняется, а скрипт падает с «unexpected EOF».
# Окно воспроизводится без гонки на `--user "$(id -u):$(id -g)"`: подменённый id на -u шлёт
# сигнал, а вторая подстановка разбирается, пока он ждёт.
mkdir -p "$tmp/trapbin"
cat >"$tmp/trapbin/id" <<EOF
#!/usr/bin/env bash
if [[ "\$*" == -u ]]; then
    read -r pid <"$tmp/runner-gate.pid"
    kill -"\$RG_SIGNAL" "\$pid"
    : >"$tmp/signal-sent"
fi
exec "$(type -P id)" "\$@"
EOF
chmod +x "$tmp/trapbin/id"
for spec in 'TERM 143' 'INT 130'; do
    read -r sig want <<<"$spec"
    rm -rf "$rwt/.gate-out"
    rm -f "$tmp/signal-sent"
    : >"$FAKE_DOCKER_CALLS"
    rg_rc=0
    # pid известен заранее (цепочка exec). INT возвращён к умолчанию: фоновому прогону он
    # достаётся заглушённым, а заглушённый на входе сигнал bash не даёт перехватить.
    (printf '%s\n' "$BASHPID" >"$tmp/runner-gate.pid" \
        && exec "${rg_env[@]}" RG_SIGNAL="$sig" PATH="$tmp/trapbin:$PATH" \
            env --default-signal=INT,TERM bash "$rwt/scripts/gate/runner-gate.sh" "$rsha") \
        >"$out" 2>&1 || rg_rc=$?
    [[ -e "$tmp/signal-sent" ]] || { cat "$out" >&2; fail "runner-gate: $sig при разборе \$(...) не отправлен"; }
    grep -qE "^rm -f canterlot-gate-${rsha:0:12}-[0-9a-f]{8}\$" "$FAKE_DOCKER_CALLS" \
        || { cat "$out" "$FAKE_DOCKER_CALLS" >&2; fail "runner-gate: $sig при разборе \$(...): обработчик не выполнен (код $rg_rc)"; }
    [[ "$rg_rc" == "$want" ]] || { cat "$out" >&2; fail "runner-gate: код после $sig при разборе \$(...): $rg_rc, а не $want"; }
    if grep -q 'unexpected EOF' "$out"; then cat "$out" >&2; fail "runner-gate: $sig уронил разбор строки ловушки"; fi
    if grep -qE '^(create|start) ' "$FAKE_DOCKER_CALLS"; then fail "runner-gate: после $sig контейнер всё равно запущен"; fi
done

# Отмена, пока контейнер не запущен: после выхода скрипта и клиента docker контейнера с этим
# именем не остаётся. Подменный docker даёт клиенту продолжить только после уборки по имени —
# самый неудачный порядок. Вывод идёт через канал: `cat` ждёт конца и скрипта, и всех
# клиентов и «демона», поэтому проверки видят итог.
race="$tmp/race"
reset_race() {
    rm -rf "$rwt/.gate-out" "$tmp/race"
    mkdir -p "$race/containers"
    mkfifo "$race/release" "$race/ready"
    rm -f "$tmp/signal-sent"
    : >"$FAKE_DOCKER_CALLS"
}
assert_race() {
    local what=$1 want=$2
    [[ "$rg_rc" == "$want" ]] || { cat "$out" "$FAKE_DOCKER_CALLS" >&2; fail "$what: код $rg_rc, а не $want"; }
    grep -q 'сигнал: убираю контейнер' "$out" || { cat "$out" >&2; fail "$what: доклад обработчика не дошёл до вывода"; }
    if grep -q '^hold: no release' "$FAKE_DOCKER_CALLS"; then fail "$what: подмена docker не дождалась уборки"; fi
    [[ -z "$(ls -A "$race/containers")" ]] \
        || { cat "$out" "$FAKE_DOCKER_CALLS" >&2; fail "$what: контейнер пережил скрипт"; }
}

# Сигнал между командами сразу после `&`: точка 1 — до `run_pid=$!`, точка 2 — после него,
# до `wait`. Ловушка DEBUG приходит из BASH_ENV, сам скрипт не меняется.
cat >"$tmp/debughook.sh" <<'EOF'
if [[ -n "${RG_AT:-}" && "$0" == */runner-gate.sh ]]; then
    rg_seen=0
    trap '[[ -z "${!:-}" ]] || { ((++rg_seen != RG_AT)) || { printf "%s\n" "$BASH_COMMAND" >"$RG_SENT"; kill -"$RG_SIGNAL" $$; }; }' DEBUG
fi
EOF
for spec in 'TERM 143 1' 'TERM 143 2' 'INT 130 1' 'INT 130 2'; do
    read -r sig want at <<<"$spec"
    what="runner-gate: $sig в точке $at после запуска клиента"
    reset_race
    exec {hold}<>"$race/release"
    rg_rc=0
    "${rg_env[@]}" FAKE_DOCKER_STATE="$race" FAKE_DOCKER_HOLD=start \
        BASH_ENV="$tmp/debughook.sh" RG_AT="$at" RG_SIGNAL="$sig" RG_SENT="$tmp/signal-sent" \
        env --default-signal=INT,TERM bash "$rwt/scripts/gate/runner-gate.sh" "$rsha" 2>&1 \
        | cat >"$out" || rg_rc=$?
    exec {hold}>&-
    [[ -e "$tmp/signal-sent" ]] || { cat "$out" >&2; fail "$what: сигнал не отправлен"; }
    # shellcheck disable=SC2016 # буквальный текст команд скрипта
    if ((at == 1)); then cmd='run_pid=$!'; else cmd='wait "$run_pid"'; fi
    [[ "$(cat "$tmp/signal-sent")" == "$cmd"* ]] \
        || fail "$what: сигнал пришёл перед «$(cat "$tmp/signal-sent")», а не перед «$cmd»"
    assert_race "$what" "$want"
    grep -q '^start refused: no such container' "$FAKE_DOCKER_CALLS" \
        || { cat "$out" "$FAKE_DOCKER_CALLS" >&2; fail "$what: удержанный запуск не дошёл до конца"; }
done

# Отмена задачи (сигнал всей сессии) во время `docker create`: клиент docker по сигналу
# бросает запрос, а демон создаёт контейнер всё равно. Клиент должен пережить отмену, чтобы
# уборка шла уже после создания.
own_sid=$(ps -o sid= -p $$ | tr -d ' ')
for spec in 'TERM 143' 'INT 130'; do
    read -r sig want <<<"$spec"
    what="runner-gate: $sig всей сессии во время docker create"
    reset_race
    exec {hold}<>"$race/release"
    rg_rc=0
    # shellcheck disable=SC2016 # раскрывается во внутреннем bash
    setsid -w bash -c 'echo $$ >"$1"; shift; exec "$@"' session "$race/sid" \
        "${rg_env[@]}" FAKE_DOCKER_STATE="$race" FAKE_DOCKER_HOLD=create \
        FAKE_DOCKER_SIGNAL="$sig" FAKE_DOCKER_OWN_SID="$own_sid" \
        env --default-signal=INT,TERM bash "$rwt/scripts/gate/runner-gate.sh" "$rsha" 2>&1 \
        | cat >"$out" || rg_rc=$?
    exec {hold}>&-
    assert_race "$what" "$want"
    grep -q '^appeared canterlot-gate-' "$FAKE_DOCKER_CALLS" \
        || { cat "$out" "$FAKE_DOCKER_CALLS" >&2; fail "$what: демон не создал контейнер, проверка пуста"; }
    if grep -q '^start ' "$FAKE_DOCKER_CALLS"; then fail "$what: после отмены контейнер всё равно запущен"; fi
done

# gate-remote.sh --local: рабочая копия — связанный worktree этого репозитория, и
# контейнеру нужен общий каталог git по его собственному пути (иначе in-container.sh не
# сверит HEAD). Docker подменён, рабочая копия убирается скриптом сама.
# Случай гоняется всегда, в том числе в быстром контейнере, где общий каталог
# настоящей копии смонтирован только на чтение: вместо записи в него — своя
# синтетическая копия репозитория под временным каталогом теста с настоящим
# gate-remote.sh и его входами, а общий каталог берётся из неё.
gr_repo="$tmp/gr-fixture"
mkdir -p "$gr_repo/scripts/gate" "$gr_repo/docker/gate"
cp scripts/gate-remote.sh "$gr_repo/scripts/gate-remote.sh"
cp scripts/gate/in-container.sh "$gr_repo/scripts/gate/in-container.sh"
cp docker/gate/Dockerfile "$gr_repo/docker/gate/Dockerfile"
cp rust-toolchain.toml "$gr_repo/rust-toolchain.toml"
printf 'fixture\n' >"$gr_repo/tracked"
(
    cd "$gr_repo"
    git init -q
    git config user.email gate@example.invalid
    git config user.name gate
    git config commit.gpgsign false
    git add .
    git commit -qm fixture
)
gr_common=$(git -C "$gr_repo" rev-parse --path-format=absolute --git-common-dir)
: >"$FAKE_DOCKER_CALLS"
export FAKE_DOCKER_WRITE=1
run 0 env CANTERLOT_DOCKER="$fake_docker" CANTERLOT_GATE_OUT="$tmp/gr-out" CANTERLOT_GATE_CACHE="$tmp/gr-cache" \
    bash "$gr_repo/scripts/gate-remote.sh" HEAD --local
unset FAKE_DOCKER_WRITE
run_line=$(grep '^run ' "$FAKE_DOCKER_CALLS") || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'gate-remote --local: нет docker run'; }
common=$gr_common
src_host=$(sed -n 's/.* -v \([^ ]*\):\/src .*/\1/p' <<<"$run_line")
[[ "$src_host" == "$common"/canterlot-gate/src-* ]] || fail "gate-remote --local: рабочая копия не там: $src_host"
grep -qF -- " -v $common:$common:ro " <<<"$run_line" || fail "gate-remote --local: общий каталог git не смонтирован только на чтение: $run_line"
grep -qF -- ' -e CANTERLOT_GATE_CONTAINER=1 ' <<<"$run_line" || fail "gate-remote --local: контейнер не получил метку CANTERLOT_GATE_CONTAINER: $run_line"
grep -qE '^tmpfs /tmp:exec,size=[0-9]+[kmg]$' "$FAKE_DOCKER_CALLS" \
    || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'gate-remote --local: /tmp не tmpfs с exec и размером'; }
if grep -q '^tmp ' "$FAKE_DOCKER_CALLS"; then fail 'gate-remote --local: на /tmp смонтирован каталог хоста'; fi
[[ ! -e "$src_host" ]] || fail 'gate-remote --local: рабочая копия после прогона не убрана'

# Каждый локальный гейт этого файла убрал свой каталог в памяти.
[[ -z "$(ls -A "$shm")" ]] || { ls -la "$shm" >&2; fail "в корне каталогов в памяти остались каталоги гейтов"; }

# --- быстрый прогон ветки: scripts/gate/fast-job.sh и runner-fast.sh ---
bash scripts/gate/test-fast-output.sh
python3 -I scripts/gate/test_advisories.py
python3 -I scripts/gate/test-scroll.py
# Синтетические git-репозитории во временном каталоге и fake docker: настоящих
# машин, сети и контейнера нет. Seed с тремя коммитами: base, head (обычный файл),
# dockerhead (файл в docker/compose/web).
fast_uuid='00000000-0000-4000-8000-0000000000bb'
fast_uuid2='00000000-0000-4000-8000-0000000000cc'
new_fast_seed() {
    local dir=$1
    mkdir -p "$dir/scripts/gate" "$dir/scripts/deploy" "$dir/docker/gate" \
        "$dir/docker/compose/web" "$dir/crates/widget"
    cp scripts/gate/fast-job.sh scripts/gate/runner-fast.sh scripts/gate/in-container.sh \
        "$dir/scripts/gate/"
    cp scripts/deploy/changed.sh scripts/deploy/traps.sh "$dir/scripts/deploy/"
    printf 'FROM scratch\n' >"$dir/docker/gate/Dockerfile"
    printf '[toolchain]\nchannel = "1.99.1"\n' >"$dir/rust-toolchain.toml"
    printf '.fast-out/\n.gate-out/\ntarget/\n' >"$dir/.gitignore"
    printf 'widget one\n' >"$dir/crates/widget/lib.rs"
    (
        cd "$dir"
        git init -q
        git config user.email gate@example.invalid
        git config user.name gate
        git config commit.gpgsign false
        git add .
        git commit -qm base
        printf 'widget two\n' >crates/widget/lib.rs
        git add .
        git commit -qm head
        printf 'web image fixture\n' >docker/compose/web/fixture.txt
        git add .
        git commit -qm dockerhead
    )
    fseed_dir=$dir
    fbase_sha=$(git -C "$dir" rev-parse HEAD~2)
    fhead_sha=$(git -C "$dir" rev-parse HEAD~1)
    fdocker_sha=$(git -C "$dir" rev-parse HEAD)
}

# fast-job.sh: минимальный JSON задачи, без env и labels, rev ровно HEAD,
# база — merge-base, а не ссылка; грязное дерево, пустой diff, чужая база и
# Docker-diff задачу не дают.
fr="$tmp/fast-repo"
new_fast_seed "$fr"
git -C "$fr" checkout -q "$fhead_sha"
run 0 bash "$fr/scripts/gate/fast-job.sh" "$fbase_sha"
python3 - "$fr" "$fhead_sha" "$fbase_sha" "$out" <<'PY' || fail 'fast-job: неверный JSON задачи'
import json, os, sys
repo, head, base, path = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
doc = json.load(open(path))
assert set(doc) == {"machine", "placement", "lease", "source", "outputs",
                    "shell", "timeout_minutes", "wait_seconds"}, doc
assert doc["machine"] == "auto"
assert doc["placement"] == ["runner", "local"]
assert doc["lease"] == "gate"
assert doc["source"] == {"repo": os.path.realpath(repo), "rev": head}, doc["source"]
assert doc["outputs"] == [".fast-out"]
assert doc["shell"] == f"scripts/gate/runner-fast.sh {head} {base}"
assert doc["wait_seconds"] == 0 and doc["timeout_minutes"] >= 120
PY
: >"$fr/stray"
run 1 bash "$fr/scripts/gate/fast-job.sh" "$fbase_sha"
if grep -q '"machine"' "$out"; then cat "$out" >&2; fail 'fast-job: грязное дерево дало JSON'; fi
rm -f "$fr/stray"
run 1 bash "$fr/scripts/gate/fast-job.sh" "$fhead_sha"
run 1 bash "$fr/scripts/gate/fast-job.sh" nosuchref
run 2 bash "$fr/scripts/gate/fast-job.sh"
git -C "$fr" checkout -q --orphan other
git -C "$fr" commit -q --allow-empty -m orphan
fr_orphan=$(git -C "$fr" rev-parse HEAD)
git -C "$fr" checkout -q "$fhead_sha"
run 1 bash "$fr/scripts/gate/fast-job.sh" "$fr_orphan"
grep -q 'merge-base\|предк\|баз' "$out" || { cat "$out" >&2; fail 'fast-job: нет отказа для базы без общего предка'; }
git -C "$fr" checkout -q "$fdocker_sha"
run 1 bash "$fr/scripts/gate/fast-job.sh" "$fbase_sha"
grep -q 'Docker' "$out" || { cat "$out" >&2; fail 'fast-job: нет отказа для Docker-diff'; }
grep -q 'scripts/check.sh' "$out" || { cat "$out" >&2; fail 'fast-job: нет направления на локальную проверку'; }
git -C "$fr" checkout -q "$fhead_sha"

# Связанный worktree живёт в другом месте: source.repo — основная копия.
flink="$tmp/fast-linked"
git -C "$fr" worktree add -q --detach "$flink" "$fhead_sha"
run 0 bash "$flink/scripts/gate/fast-job.sh" "$fbase_sha"
python3 - "$fr" "$flink" "$out" <<'PY' || fail 'fast-job из worktree: source.repo не основная копия'
import json, os, sys
primary, linked, path = sys.argv[1], sys.argv[2], sys.argv[3]
repo = json.load(open(path))["source"]["repo"]
assert repo == os.path.realpath(primary), repo
assert repo != os.path.realpath(linked)
PY
git -C "$fr" worktree remove --force "$flink"

# status.showUntrackedFiles=no у пользователя не должен прятать неотслеживаемое:
# fast-job передаёт --untracked-files=all явно.
git -C "$fr" config status.showUntrackedFiles no
mkdir -p "$fr/straydir"
: >"$fr/straydir/file"
run 1 bash "$fr/scripts/gate/fast-job.sh" "$fbase_sha"
git -C "$fr" config --unset status.showUntrackedFiles
rm -rf "$fr/straydir"

# runner-fast.sh в рабочей копии задачи раннера (<корень>/jobs/<домен>/<задача>).
froot="$tmp/fast-runner"
new_fast_seed "$froot/seed"
mkdir -p "$froot/repos/personal" "$froot/jobs/personal"
git clone -q --bare "$fseed_dir" "$froot/repos/personal/key.git"
git -C "$froot/repos/personal/key.git" worktree add -q --detach \
    "$froot/jobs/personal/$fast_uuid" "$fhead_sha"
fwt="$froot/jobs/personal/$fast_uuid"
: >"$froot/worker.toml"
fast_env=(env CANTERLOT_DOCKER="$fake_docker")
fast_runner="$fwt/scripts/gate/runner-fast.sh"

: >"$FAKE_DOCKER_CALLS"
run 1 "${rg_env[@]}" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'result.txt' "$out" || { cat "$out" >&2; fail 'runner-fast: код 0 без результата не отклонён'; }

export FAKE_DOCKER_FAST_WRITE=1
run 0 "${fast_env[@]}" CANTERLOT_RUNNER_NAME=runner-a bash "$fast_runner" "$fhead_sha" "$fbase_sha"
run_line=$(grep '^create ' "$FAKE_DOCKER_CALLS") || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-fast: нет docker create'; }
grep -q -- "--name canterlot-fast-${fhead_sha:0:12}-[0-9a-f]\{8\} " <<<"$run_line" \
    || fail "runner-fast: нет имени canterlot-fast-<sha12>-<случайное>: $run_line"
for cache in cargo target npm; do
    grep -qF -- "-v $froot/cache-fast/personal/key/$cache:" <<<"$run_line" \
        || fail "runner-fast: кэш $cache не в отдельном fast-каталоге: $run_line"
done
if grep -qF -- "-v $froot/cache/" <<<"$run_line"; then fail 'runner-fast: fast-прогон пишет в кэш полного гейта'; fi
assert_git_mounted "$run_line" "$fwt" 'runner-fast'
grep -qF -- "-v $fwt/.fast-out:/out" <<<"$run_line" || fail 'runner-fast: результат не в .fast-out'
grep -qF -- "-v $fwt/scripts/gate/in-container.sh:/build/in-container.sh:ro" <<<"$run_line" \
    || fail 'runner-fast: in-container.sh не из этой рабочей копии'
grep -qF -- ' -e CANTERLOT_FAST_CONTAINER=1 ' <<<"$run_line" || fail 'runner-fast: нет метки CANTERLOT_FAST_CONTAINER'
grep -qF -- ' -e CARGO_HOME=/cache/cargo ' <<<"$run_line" || fail 'runner-fast: нет CARGO_HOME=/cache/cargo (кэш инструментов гейта)'
if grep -q -- '--network host' <<<"$run_line"; then fail 'runner-fast: контейнер получил сеть хоста'; fi
if grep -qE -- '(^| )-e [A-Za-z_]*PROXY=' <<<"$run_line"; then fail 'runner-fast: контейнер получил переменные прокси'; fi
grep -qE -- "bash /build/in-container.sh --src /src --out /out --sha ${fhead_sha:0:12} --fast --base $fbase_sha --head $fhead_sha" <<<"$run_line" \
    || fail "runner-fast: не та команда в контейнере: $run_line"
grep -qx "head=$fhead_sha" "$fwt/.fast-out/result.txt" || fail 'runner-fast: в result.txt нет полного head'
grep -qx "base=$fbase_sha" "$fwt/.fast-out/result.txt" || fail 'runner-fast: в result.txt нет полного base'
grep -qx 'exit=0' "$fwt/.fast-out/result.txt" || fail 'runner-fast: в result.txt нет exit=0'
grep -q 'fake fast check log' "$fwt/.fast-out/check.log" || fail 'runner-fast: нет check.log в .fast-out'
[[ ! -e "$fwt/.gate-out" ]] || fail 'runner-fast создал .gate-out'
if find "$fwt" -name '*.ok' -print | grep -q .; then fail 'runner-fast создал аттестацию .ok'; fi

# Остаток .fast-out от прежнего прогона: отказ до docker; после уборки — снова успех на тёплом кэше.
: >"$FAKE_DOCKER_CALLS"
run 1 "${fast_env[@]}" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'не пуст' "$out" || { cat "$out" >&2; fail 'runner-fast: непустой .fast-out не отклонён'; }
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-fast: docker вызван при непустом .fast-out'
rm -rf "$fwt/.fast-out"
run 0 "${fast_env[@]}" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
[[ -d "$froot/cache-fast/personal/key/target" ]] || fail 'runner-fast: тёплый fast-кэш потерян'

# Отказы аргументов и дерева — до docker.
rm -rf "$fwt/.fast-out"
: >"$FAKE_DOCKER_CALLS"
run 1 "${fast_env[@]}" bash "$fast_runner" 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef' "$fbase_sha"
run 1 "${fast_env[@]}" bash "$fast_runner" "$fhead_sha" "$fhead_sha"
run 1 "${fast_env[@]}" bash "$fast_runner" not-a-sha "$fbase_sha"
run 2 "${fast_env[@]}" bash "$fast_runner" "$fhead_sha"
: >"$fwt/stray"
run 1 "${fast_env[@]}" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'грязн' "$out" || { cat "$out" >&2; fail 'runner-fast: нет отказа для грязного дерева'; }
rm -f "$fwt/stray"
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-fast: docker вызван при отказе предусловий'

# Docker-diff отклоняется раннером до docker, с направлением на локальную проверку.
git -C "$froot/repos/personal/key.git" worktree add -q --detach \
    "$froot/jobs/personal/$fast_uuid2" "$fdocker_sha"
fdwt="$froot/jobs/personal/$fast_uuid2"
: >"$FAKE_DOCKER_CALLS"
run 1 "${fast_env[@]}" bash "$fdwt/scripts/gate/runner-fast.sh" "$fdocker_sha" "$fbase_sha"
grep -q 'Docker' "$out" || { cat "$out" >&2; fail 'runner-fast: нет отказа для Docker-diff'; }
grep -q 'scripts/check.sh' "$out" || { cat "$out" >&2; fail 'runner-fast: нет направления на локальную проверку'; }
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-fast: docker вызван для Docker-diff'
[[ ! -e "$fdwt/.fast-out/result.txt" && ! -e "$fdwt/.gate-out" ]] || fail 'runner-fast: Docker-diff оставил результат'
git -C "$froot/repos/personal/key.git" worktree remove --force "$fdwt"

# Символическая ссылка в fast-кэше отклоняется до docker.
rm -rf "$froot/cache-fast/personal/key/cargo"
ln -s "$tmp" "$froot/cache-fast/personal/key/cargo"
run 1 "${fast_env[@]}" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'ссыл' "$out" || { cat "$out" >&2; fail 'runner-fast: ссылка в кэше не отклонена'; }
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-fast: docker вызван при ссылке в кэше'
rm "$froot/cache-fast/personal/key/cargo"
mkdir -p "$froot/cache-fast/personal/key/cargo"

# Промежуточная ссылка в пути кэша отклоняется до mkdir: каталоги в canary не создаются.
rm -rf "$froot/cache-fast"
mkdir -p "$tmp/fast-canary"
ln -s "$tmp/fast-canary" "$froot/cache-fast"
: >"$FAKE_DOCKER_CALLS"
run 1 "${fast_env[@]}" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'fast-кэша' "$out" || { cat "$out" >&2; fail 'runner-fast: промежуточная ссылка кэша не отклонена'; }
[[ -z "$(ls -A "$tmp/fast-canary")" ]] || { ls -la "$tmp/fast-canary" >&2; fail 'runner-fast: mkdir ушёл через ссылку в canary'; }
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-fast: docker вызван при промежуточной ссылке кэша'
rm "$froot/cache-fast"

# Провал проверки проходит кодом наружу и записан в result.txt; пустой результат при коде 0 — провал.
run 3 "${fast_env[@]}" FAKE_DOCKER_RUN_RC=3 bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -qx 'exit=3' "$fwt/.fast-out/result.txt" || fail 'runner-fast: exit=3 не записан в result.txt'
if find "$fwt" -name '*.ok' -print | grep -q .; then fail 'runner-fast: провал создал аттестацию'; fi
rm -rf "$fwt/.fast-out"
run 1 env -u FAKE_DOCKER_FAST_WRITE -u FAKE_DOCKER_WRITE "${rg_env[@]}" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'result.txt' "$out" || { cat "$out" >&2; fail 'runner-fast: нет отказа без результата при коде 0'; }

# result.txt ссылкой наружу — отказ до чтения и append: canary не тронут.
rm -rf "$fwt/.fast-out"
flink_target="$tmp/fast-link-target"
run 1 "${fast_env[@]}" FAKE_DOCKER_FAST_WRITE=1 FAKE_DOCKER_FAST_LINK=1 \
    FAKE_DOCKER_LINK_TARGET="$flink_target" bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'result.txt' "$out" || { cat "$out" >&2; fail 'runner-fast: ссылка result.txt не отклонена'; }
grep -qx 'canary' "$flink_target" || { cat "$flink_target" >&2; fail 'runner-fast: append ушёл по ссылке из .fast-out'; }

# Дубль поля в result.txt — отказ, а не первое попавшееся значение.
rm -rf "$fwt/.fast-out"
run 1 "${fast_env[@]}" FAKE_DOCKER_FAST_WRITE=1 FAKE_DOCKER_FAST_DUP=1 \
    bash "$fast_runner" "$fhead_sha" "$fbase_sha"
grep -q 'ровно один' "$out" || { cat "$out" >&2; fail 'runner-fast: дубль поля head не отклонён'; }
unset FAKE_DOCKER_FAST_WRITE

# Рабочая копия носителя (<родитель>/.canterlot-jobs/<репозиторий>/<задача-с-попыткой>):
# кэш — fast-cache рядом с задачами этого репозитория, а не внутри чужой копии.
croot="$tmp/fast-carrier"
cprimary="$croot/myrepo"
git clone -q "$fseed_dir" "$cprimary"
git -C "$cprimary" checkout -q "$fhead_sha"
mkdir -p "$croot/.canterlot-jobs/myrepo"
cwt="$croot/.canterlot-jobs/myrepo/${fast_uuid2}-2"
git -C "$cprimary" worktree add -q --detach "$cwt" "$fhead_sha"
: >"$FAKE_DOCKER_CALLS"
run 0 "${fast_env[@]}" FAKE_DOCKER_FAST_WRITE=1 bash "$cwt/scripts/gate/runner-fast.sh" "$fhead_sha" "$fbase_sha"
run_line=$(grep '^create ' "$FAKE_DOCKER_CALLS") || fail 'runner-fast (носитель): нет docker create'
grep -qF -- "-v $croot/.canterlot-jobs/myrepo/fast-cache/target:/src/target" <<<"$run_line" \
    || fail "runner-fast (носитель): кэш не в fast-cache репозитория: $run_line"
assert_git_mounted "$run_line" "$cwt" 'runner-fast (носитель)'
grep -qx 'exit=0' "$cwt/.fast-out/result.txt" || fail 'runner-fast (носитель): нет exit=0 в result.txt'
[[ ! -e "$cwt/.gate-out" ]] || fail 'runner-fast (носитель): создан .gate-out'

# Неизвестное расположение рабочей копии отклоняется до docker.
mkdir -p "$tmp/fast-unknown"
cp -a "$cwt" "$tmp/fast-unknown/$fast_uuid"
: >"$FAKE_DOCKER_CALLS"
run 1 "${fast_env[@]}" bash "$tmp/fast-unknown/$fast_uuid/scripts/gate/runner-fast.sh" "$fhead_sha" "$fbase_sha"
grep -q 'jobs' "$out" || { cat "$out" >&2; fail 'runner-fast: нет отказа для неизвестного расположения'; }
[[ ! -s "$FAKE_DOCKER_CALLS" ]] || fail 'runner-fast: docker вызван для неизвестного расположения'

# TERM убирает ровно свой контейнер по имени и выходит с 143.
rm -rf "$fwt/.fast-out"
: >"$FAKE_DOCKER_CALLS"
fpid="$tmp/fast-docker.pid"
rm -f "$fpid"
"${rg_env[@]}" FAKE_DOCKER_PIDFILE="$fpid" bash "$fwt/scripts/gate/runner-fast.sh" "$fhead_sha" "$fbase_sha" \
    >"$out" 2>&1 &
frun_pid=$!
for _ in $(seq 1 100); do
    [[ -s "$fpid" ]] && break
    sleep 0.1
done
[[ -s "$fpid" ]] || { cat "$out" >&2; fail 'runner-fast TERM: контейнер не стартовал'; }
kill -TERM "$frun_pid"
frc=0
wait "$frun_pid" || frc=$?
[[ "$frc" == 143 ]] || { cat "$out" >&2; fail "runner-fast TERM: код $frc, а не 143"; }
fname=$(sed -n 's/^create .*--name \(canterlot-fast-[0-9a-f]*-[0-9a-f]*\) .*/\1/p' "$FAKE_DOCKER_CALLS")
[[ -n "$fname" ]] || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-fast TERM: не нашли имя контейнера'; }
grep -qx "rm -f $fname" "$FAKE_DOCKER_CALLS" || { cat "$FAKE_DOCKER_CALLS" >&2; fail 'runner-fast TERM: контейнер не убран по имени'; }
[[ ! -e "$fwt/.gate-out" ]] || fail 'runner-fast TERM: создан .gate-out'

# in-container.sh --fast: без --head — usage, битая база и чужой полный HEAD — отказ до шагов.
mkdir -p "$tmp/fast-out-empty"
run 2 bash scripts/gate/in-container.sh --src "$fwt" --out "$tmp/fast-out-empty" \
    --sha "${fhead_sha:0:12}" --fast --base "$fbase_sha"
run 1 bash scripts/gate/in-container.sh --src "$fwt" --out "$tmp/fast-out-empty" \
    --sha "${fhead_sha:0:12}" --fast --base not-a-sha --head "$fhead_sha"
grep -q 'base' "$out" || { cat "$out" >&2; fail 'in-container --fast: нет отказа для битой базы'; }
run 1 env CANTERLOT_GATE_CONTAINER=1 bash scripts/gate/in-container.sh --src "$fwt" \
    --out "$tmp/fast-out-empty" --sha "${fhead_sha:0:12}" --fast --base "$fbase_sha" \
    --head 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef'
grep -q 'HEAD' "$out" || { cat "$out" >&2; fail 'in-container --fast: нет отказа для чужого HEAD'; }

# Битый индекс: git status падает, и пустой вывод упавшей команды чистотой не считается.
mkdir -p "$tmp/fast-out-empty2"
fwt_index=$(git -C "$fwt" rev-parse --path-format=absolute --git-path index)
cp "$fwt_index" "$tmp/fast-index.bak"
printf 'garbage' >"$fwt_index"
run 1 env CANTERLOT_GATE_CONTAINER=1 bash scripts/gate/in-container.sh --src "$fwt" \
    --out "$tmp/fast-out-empty2" --sha "${fhead_sha:0:12}" --fast --base "$fbase_sha" \
    --head "$fhead_sha"
cp "$tmp/fast-index.bak" "$fwt_index"
grep -q 'git status' "$out" || { cat "$out" >&2; fail 'in-container --fast: упавший git status принят за чистоту'; }

# Прямой локальный check.sh --fast сохраняет одобренную семантику: Docker-diff
# без демона маршрутный отказ не получает (шаги честно сообщат skip сами),
# отказ живёт только в fast-job/runner/in-container --fast. А вот ошибка
# вычисления diff у помощника — код 2, не разрешение.
ck="$tmp/check-repo"
mkdir -p "$ck/scripts/deploy" "$ck/fakehome/.cargo"
cp scripts/check.sh scripts/lease.sh "$ck/scripts/"
cp scripts/deploy/changed.sh "$ck/scripts/deploy/"
: >"$ck/fakehome/.cargo/env"
printf 'one\n' >"$ck/tracked"
(
    cd "$ck"
    git init -q
    git config user.email gate@example.invalid
    git config user.name gate
    git config commit.gpgsign false
    git add .
    git commit -qm base
    mkdir -p docker/compose/web
    printf 'fixture\n' >docker/compose/web/fixture.txt
    git add .
    git commit -qm dockerhead
)
ck_base=$(git -C "$ck" rev-parse HEAD^)
env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_CONTAINER=1 HOME="$ck/fakehome" \
    bash "$ck/scripts/check.sh" --fast --base "$ck_base" >"$out" 2>&1 || true
grep -q 'режим: fast' "$out" || { cat "$out" >&2; fail 'check.sh --fast: прямой запуск не дошёл до селектора diff'; }
if grep -q 'настоящего Docker' "$out"; then cat "$out" >&2; fail 'check.sh --fast: прямой локальный запуск получил маршрутный Docker-отказ'; fi
docker_rc=0
# shellcheck disable=SC1091 # путь задаётся синтетической копией
(cd "$ck" && source scripts/deploy/changed.sh && fast_docker_changed "$ck_base") || docker_rc=$?
[[ "$docker_rc" == 0 ]] || fail "fast_docker_changed: Docker-diff не распознан (код $docker_rc)"
docker_rc=0
# shellcheck disable=SC1091 # путь задаётся синтетической копией
(cd "$ck" && source scripts/deploy/changed.sh && fast_docker_changed 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef') || docker_rc=$?
[[ "$docker_rc" == 2 ]] || fail "fast_docker_changed: ошибка diff не дала код 2 (код $docker_rc)"
git -C "$ck" reset -q --hard HEAD^
printf 'two\n' >"$ck/tracked"
git -C "$ck" add tracked
git -C "$ck" commit -qm regular
docker_rc=0
# shellcheck disable=SC1091 # путь задаётся синтетической копией
(cd "$ck" && source scripts/deploy/changed.sh && fast_docker_changed "$ck_base") || docker_rc=$?
[[ "$docker_rc" == 1 ]] || fail "fast_docker_changed: обычный diff не чист (код $docker_rc)"
env CANTERLOT_NO_LEASE=1 CANTERLOT_GATE_CONTAINER=1 HOME="$ck/fakehome" \
    bash "$ck/scripts/check.sh" --fast --base "$ck_base" >"$out" 2>&1 || true
if grep -q 'настоящего Docker' "$out"; then cat "$out" >&2; fail 'check.sh --fast: обычный diff отклонён как Docker'; fi

# --- свежесть тёплого target: время отслеживаемых файлов до первой сборки ---
# Синтетический Cargo-проект без зависимостей в стабильном каталоге (как /src в
# контейнере): build.rs смотрит каталог probe/ целиком, main.rs меняется в том
# же пути. B пишется и коммитится, затем файлам и каталогам ставится явное
# старое время (эпоха 946684800) — как у копии, созданной до очереди аренды:
# тёплая сборка без освежения обязана показать устаревшие mainA-A, после
# освежения — mainB-B. Ожиданий по времени нет, только явные метки.
eval "$(sed -n '/^refresh_tracked_mtimes() {$/,/^}$/p' scripts/gate/in-container.sh)"
declare -F refresh_tracked_mtimes >/dev/null \
    || fail 'refresh_tracked_mtimes не извлёкся из in-container.sh'
command -v cargo >/dev/null || fail 'нет cargo для синтетического репродуктора свежести'
fresh_old=946684800
fresh_root="$tmp/freshness"
fresh_proj="$fresh_root/src"
mkdir -p "$fresh_proj/src" "$fresh_proj/probe"
cat >"$fresh_proj/Cargo.toml" <<'EOF'
[package]
name = "freshness-probe"
version = "0.1.0"
edition = "2021"

[workspace]
EOF
cat >"$fresh_proj/build.rs" <<'EOF'
fn main() {
    println!("cargo:rerun-if-changed=probe");
    let v = std::fs::read_to_string("probe/value.txt").unwrap();
    println!("cargo:rustc-env=PROBE={}", v.trim());
}
EOF
printf 'fn main() { println!("mainA-{}", env!("PROBE")); }\n' >"$fresh_proj/src/main.rs"
printf 'A\n' >"$fresh_proj/probe/value.txt"
printf '#!/bin/sh\necho tool\n' >"$fresh_proj/tool.sh"
chmod 0755 "$fresh_proj/tool.sh"
(
    cd "$fresh_proj"
    git init -q
    git config user.email gate@example.invalid
    git config user.name gate
    git config commit.gpgsign false
    git add .
    git commit -qm A
)
fresh_env=(env CARGO_HOME="$fresh_root/cargo-home" CARGO_TARGET_DIR="$fresh_root/target" CARGO_NET_OFFLINE=true)
fresh_run() {
    "${fresh_env[@]}" cargo build --quiet --offline --manifest-path "$fresh_proj/Cargo.toml" \
        >"$out" 2>&1 || { cat "$out" >&2; return 1; }
    "$fresh_root/target/debug/freshness-probe"
}
got=$(fresh_run) || fail 'синтетическая сборка A упала'
[[ "$got" == 'mainA-A' ]] || fail "синтетика A: вывод $got вместо mainA-A"
printf 'fn main() { println!("mainB-{}", env!("PROBE")); }\n' >"$fresh_proj/src/main.rs"
printf 'B\n' >"$fresh_proj/probe/value.txt"
git -C "$fresh_proj" add .
git -C "$fresh_proj" commit -qm B
touch -d "@$fresh_old" "$fresh_proj/Cargo.toml" "$fresh_proj/build.rs" "$fresh_proj/tool.sh" \
    "$fresh_proj/src/main.rs" "$fresh_proj/probe/value.txt" \
    "$fresh_proj/src" "$fresh_proj/probe" "$fresh_proj"
touch -a -d "@$fresh_old" "$fresh_proj/tool.sh"
got=$(fresh_run) || fail 'синтетическая тёплая сборка B упала'
[[ "$got" == 'mainA-A' ]] \
    || fail "тёплая сборка без освежения не устарела ($got вместо mainA-A): репродуктор не детерминирован"
run 0 refresh_tracked_mtimes "$fresh_proj"
# Проверка atime — до любого чтения файла: git status ниже сам может обновить
# время доступа при relatime. Меняется только mtime.
[[ "$(stat -c %X "$fresh_proj/tool.sh")" == "$fresh_old" ]] \
    || fail 'освежение изменило время доступа'
[[ -z "$(git -C "$fresh_proj" status --porcelain)" ]] \
    || fail 'освежение испортило чистоту рабочей копии'
grep -qx 'B' "$fresh_proj/probe/value.txt" || fail 'освежение изменило содержимое файла'
grep -q 'mainB-' "$fresh_proj/src/main.rs" || fail 'освежение изменило содержимое main.rs'
[[ "$(stat -c %a "$fresh_proj/tool.sh")" == 755 ]] || fail 'освежение изменило режим файла'
for fresh_path in "$fresh_proj/tool.sh" "$fresh_proj/src/main.rs" "$fresh_proj/probe/value.txt" \
    "$fresh_proj/src" "$fresh_proj/probe"; do
    (( $(stat -c %Y "$fresh_path") > fresh_old )) \
        || fail "время не освежено: $fresh_path"
done
got=$(fresh_run) || fail 'синтетическая сборка после освежения упала'
[[ "$got" == 'mainB-B' ]] || fail "после освежения вывод $got вместо mainB-B"

# Охранные случаи освежения: ссылка-лист не ведёт наружу, остальные — отказ.
new_fresh_repo() {
    local dir=$1
    mkdir -p "$dir"
    (
        cd "$dir"
        git init -q
        git config user.email gate@example.invalid
        git config user.name gate
        git config commit.gpgsign false
    )
}
# Ссылка-лист: время самой ссылки освежается, цель наружу не трогается.
fg="$tmp/fresh-link"
new_fresh_repo "$fg"
printf 'outside\n' >"$fresh_root/outside.txt"
printf 'inside\n' >"$fg/real.txt"
ln -s "$fresh_root/outside.txt" "$fg/link.txt"
git -C "$fg" add .
git -C "$fg" commit -qm base
touch -d "@$fresh_old" "$fresh_root/outside.txt"
touch -h -d "@$fresh_old" "$fg/link.txt"
touch -d "@$fresh_old" "$fg/real.txt"
run 0 refresh_tracked_mtimes "$fg"
[[ "$(stat -c %Y "$fresh_root/outside.txt")" == "$fresh_old" ]] \
    || fail 'освежение пошло по ссылке наружу'
(( $(stat -c %Y "$fg/link.txt") > fresh_old )) || fail 'время самой ссылки не освежено'
[[ -z "$(git -C "$fg" status --porcelain)" ]] || fail 'освежение ссылки испортило чистоту'
# Ссылка-каталог в пути файла: отказ, файл снаружи не тронут.
fg="$tmp/fresh-linkdir"
new_fresh_repo "$fg"
mkdir -p "$fg/dir" "$fresh_root/outside-dir"
printf 'x\n' >"$fg/dir/file.txt"
git -C "$fg" add .
git -C "$fg" commit -qm base
printf 'y\n' >"$fresh_root/outside-dir/file.txt"
touch -d "@$fresh_old" "$fresh_root/outside-dir/file.txt" "$fresh_root/outside-dir"
mv "$fg/dir" "$fresh_root/fresh-linkdir-orig"
ln -s "$fresh_root/outside-dir" "$fg/dir"
run 1 refresh_tracked_mtimes "$fg"
grep -q 'ссылка' "$out" || fail 'нет отказа для ссылки-каталога в пути'
[[ "$(stat -c %Y "$fresh_root/outside-dir/file.txt")" == "$fresh_old" ]] \
    || fail 'освежение пошло через ссылку-каталог'
# Жёсткая связь: отказ, общее время не сдвинуто.
fg="$tmp/fresh-hardlink"
new_fresh_repo "$fg"
printf 'x\n' >"$fg/file.txt"
git -C "$fg" add .
git -C "$fg" commit -qm base
ln "$fg/file.txt" "$fresh_root/hardlink-outside.txt"
touch -d "@$fresh_old" "$fg/file.txt"
run 1 refresh_tracked_mtimes "$fg"
grep -q 'жёсткие связи' "$out" || fail 'нет отказа для жёсткой связи'
[[ "$(stat -c %Y "$fresh_root/hardlink-outside.txt")" == "$fresh_old" ]] \
    || fail 'освежение сдвинуло время файла с жёсткой связью'
# Отсутствующий отслеживаемый файл: отказ без создания.
fg="$tmp/fresh-missing"
new_fresh_repo "$fg"
printf 'x\n' >"$fg/file.txt"
git -C "$fg" add .
git -C "$fg" commit -qm base
mv "$fg/file.txt" "$fresh_root/fresh-missing-out.txt"
run 1 refresh_tracked_mtimes "$fg"
grep -q 'отсутствует' "$out" || fail 'нет отказа для отсутствующего файла'
[[ ! -e "$fg/file.txt" ]] || fail 'освежение создало отсутствующий файл'
# Отслеживаемый путь под target: отказ, время не сдвинуто.
fg="$tmp/fresh-target"
new_fresh_repo "$fg"
mkdir -p "$fg/target"
printf 'x\n' >"$fg/target/x.txt"
git -C "$fg" add -f target/x.txt
git -C "$fg" commit -qm base
touch -d "@$fresh_old" "$fg/target/x.txt"
run 1 refresh_tracked_mtimes "$fg"
grep -q 'запретным' "$out" || fail 'нет отказа для отслеживаемого пути под target'
[[ "$(stat -c %Y "$fg/target/x.txt")" == "$fresh_old" ]] \
    || fail 'освежение тронуло запретный каталог target'
# Обычный каталог без git: отказ.
mkdir -p "$fresh_root/notgit"
run 1 refresh_tracked_mtimes "$fresh_root/notgit"
grep -q 'FATAL' "$out" || fail 'нет отказа для каталога без git'
# Перечисление упало после одного валидного имени: отказ до касания файлов,
# частичный вывод не засчитывается. Подмена git делегирует остальное настоящему.
fg="$tmp/fresh-fakegit"
new_fresh_repo "$fg"
printf 'x\n' >"$fg/real.txt"
git -C "$fg" add .
git -C "$fg" commit -qm base
touch -d "@$fresh_old" "$fg/real.txt"
mkdir -p "$fresh_root/fakebin"
cat >"$fresh_root/fakebin/git" <<EOF
#!/usr/bin/env bash
if [[ "\$*" == *" ls-files "* ]]; then
    printf 'real.txt\\0'
    exit 3
fi
exec "$(command -v git)" "\$@"
EOF
chmod +x "$fresh_root/fakebin/git"
fake_rc=0
( export PATH="$fresh_root/fakebin:$PATH"; refresh_tracked_mtimes "$fg" ) >"$out" 2>&1 || fake_rc=$?
[[ "$fake_rc" == 1 ]] || fail "упавшее перечисление не отказало: код $fake_rc"
grep -q 'ls-files' "$out" || fail 'нет отказа для упавшего перечисления git'
[[ "$(stat -c %Y "$fg/real.txt")" == "$fresh_old" ]] \
    || fail 'частичный вывод упавшего git всё же тронул файл'

if command -v shellcheck >/dev/null 2>&1; then
    shellcheck scripts/gate.sh scripts/gate-coverage.sh scripts/gate-remote.sh \
        scripts/gate/in-container.sh scripts/gate/runner-gate.sh scripts/gate/test.sh \
        scripts/gate/fast-job.sh scripts/gate/runner-fast.sh scripts/gate/test-fast-output.sh \
        scripts/gate/fake-check-web.sh scripts/gate/fake-worker scripts/gate/fake-docker \
        || fail "shellcheck"
fi

printf 'все быстрые проверки прошли\n'
