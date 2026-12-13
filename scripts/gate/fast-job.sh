#!/usr/bin/env bash
# Подготовить задачу быстрого прогона ветки (scripts/check.sh --fast на раннере)
# для MCP-инструмента job_run и напечатать её аргументы JSON в stdout.
# Сама ничего не отправляет: задачу ставит тот, кто вызывает, с полномочиями job_run.
#
#   scripts/gate/fast-job.sh <base-ref>
#
# HEAD и база задачи — полные SHA: база — именно объект merge-base HEAD с
# <base-ref>, а не ссылка, которой на раннере может не быть. source.repo —
# основная копия репозитория (каталог общего git), а не эфемерный связанный
# worktree делегата: носитель берёт коммит по rev из основной копии. Грязное
# дерево, пустой diff, отсутствующая или неродственная база и diff по путям,
# которым нужен настоящий Docker, задачу не дают.
set -euo pipefail
export LC_ALL=C

die() { printf 'fast-job: %s\n' "$*" >&2; exit 1; }

if (($# != 1)); then
    echo 'Использование: scripts/gate/fast-job.sh <base-ref>' >&2
    exit 2
fi
base_ref=$1
[[ "$base_ref" != -* ]] || die "неверная база: $base_ref"

cd "$(dirname "${BASH_SOURCE[0]}")/../.."

head=$(git rev-parse --verify -q 'HEAD^{commit}') || die 'HEAD не коммит'
[[ "$head" =~ ^[0-9a-f]{40}$ ]] || die "HEAD не полный sha: $head"
base_commit=$(git rev-parse --verify -q "${base_ref}^{commit}") \
    || die "нет такой базы: $base_ref"
merge_base=$(git merge-base HEAD "$base_commit" 2>/dev/null) \
    || die "база $base_ref не имеет общего предка с HEAD: merge-base не строится"
[[ "$merge_base" =~ ^[0-9a-f]{40}$ ]] || die "merge-base не полный sha: $merge_base"
git merge-base --is-ancestor "$merge_base" "$head" \
    || die "merge-base $merge_base не предок HEAD $head"

# Дерево обязано быть чистым на момент разбора: задача уходит ровно по rev.
status_out=$(git status --porcelain --untracked-files=all) \
    || die 'git status не работает: чистоту дерева не доказать'
[[ -z "$status_out" ]] || die 'рабочая копия грязная: закоммитьте или уберите изменения до быстрой задачи'

[[ "$merge_base" != "$head" ]] || die 'пустой diff: merge-base равен HEAD'
changed=$(git diff --name-only "$merge_base" "$head") || die 'git diff не работает'
[[ -n "$changed" ]] || die 'пустой diff: от merge-base до HEAD ничего не менялось'

# Пути с проверками настоящего Docker быстрый контейнерный прогон не засчитывает:
# те caddy/compose-тесты без демона молча пропускаются, поэтому такой diff идёт
# на локальную проверку с Docker — здесь и явно, а не зелёным пропуском.
# shellcheck disable=SC1091 # путь к changed.sh задаётся рабочей копией
source scripts/deploy/changed.sh
docker_rc=0
fast_docker_changed "$merge_base" || docker_rc=$?
[[ "$docker_rc" != 2 ]] || die 'не удалось вычислить diff для проверок Docker: задача не выдаётся'
if ((docker_rc == 0)); then
    die "diff затрагивает проверки образов, которым нужен настоящий Docker: выполните scripts/check.sh --fast --base $merge_base локально на машине с Docker"
fi

# Основная копия: каталог общего git. У связанного worktree общий каталог —
# <основная>/.git, у bare-репозитория сам репозиторий.
git_common=$(git rev-parse --path-format=absolute --git-common-dir) \
    || die 'не удалось найти общий каталог git'
[[ -d "$git_common" && ! -L "$git_common" ]] || die "общий каталог git не найден: $git_common"
if [[ "$(basename "$git_common")" == .git ]]; then
    repo=$(dirname "$git_common")
else
    repo=$git_common
fi
repo=$(realpath -e -- "$repo") || die "не разрешить путь основной копии: $repo"
[[ -d "$repo" ]] || die "основная копия не каталог: $repo"
git -C "$repo" rev-parse --verify -q "${head}^{commit}" >/dev/null \
    || die "основная копия $repo не видит HEAD $head"
git -C "$repo" merge-base --is-ancestor "$merge_base" "$head" \
    || die "основная копия $repo не подтверждает базу $merge_base для HEAD $head"

python3 - "$repo" "$head" "$merge_base" <<'PY'
import json, sys

repo, head, base = sys.argv[1], sys.argv[2], sys.argv[3]
doc = {
    "machine": "auto",
    "placement": ["runner", "local"],
    "lease": "gate",
    "source": {"repo": repo, "rev": head},
    "outputs": [".fast-out"],
    "shell": f"scripts/gate/runner-fast.sh {head} {base}",
    "timeout_minutes": 240,
    "wait_seconds": 0,
}
print(json.dumps(doc, indent=2, ensure_ascii=False))
PY
