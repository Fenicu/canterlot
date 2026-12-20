#!/usr/bin/env bash
# Только локальные двойники заданий. Настоящий runner формирует вход, но не запускает матрицу.
set -euo pipefail
case $1 in
    input)
        bash /product/scripts/compose-e2e/runner.sh "$@"
        printf 'input\n' >&3 ;;
    verify)
        [[ $# == 9 && $2 == --input && $4 == --from-job && $6 == --updater-job && $8 == --out ]]
        jq --arg hash "$(sha256sum "$3" | cut -d' ' -f1)" --arg fault "${fault:?}" '
            {format, kind:"compose-e2e-verified", sha, version, prepare_id, mode:"split",
             synthetic:true, rehearsal:($fault == "rehearsal"), release_eligible:true, input_sha256:$hash,
             images:{candidate:.images,previous:.previous_images}, jobs:[{part:"core"},{part:"updater"}],
             cases:[.matrix[] | {name:.,status:"passed"}],
             matrix:{list:.matrix,core:.matrix[:20],updater:.matrix[20:]}}' "$3" >"$9"
        printf 'report\n' >&3 ;;
    *) exit 2 ;;
esac
