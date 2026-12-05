#!/usr/bin/env bash
# Замеры моделей диктовки на CPU. Таймируемое — только под gate-lease:
#
#   ./run.sh build        # bench-бинарник текущего дерева (патч временный, снимается)
#   ./run.sh lists        # клипы и списки WER/IT (без lease, только файлы)
#   ./run.sh timed all    # serve fake + clips + wer под одним gate-lease
#   ./run.sh score        # WER и IT-таблицы (без lease)
set -u

DIR=$(cd "$(dirname "$0")" && pwd)
REPO=$(git -C "$DIR" rev-parse --show-toplevel)
ROOT=${SPEECH_PROBE_ROOT:-/tmp/speech-model-probe}
WORK=${WORK:-/tmp/speech-model-probe-work}
OUT=${OUT:-$WORK/results}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/tmp/speech-model-probe-work/cargo-current}
WORKER=${CANTERLOT_WORKER:-canterlot-worker}
mkdir -p "$OUT"

build() {
  git -C "$REPO" apply "$REPO/spikes/speech-cpu-probe/patches/bench.patch"
  cargo build --release --manifest-path "$REPO/Cargo.toml" -p canterlot-speech
  git -C "$REPO" apply -R "$REPO/spikes/speech-cpu-probe/patches/bench.patch"
  echo "built: $CARGO_TARGET_DIR/release/canterlot-speech"
  git -C "$REPO" status --short | head
}

lists() {
  python3 "$DIR/scripts/make-lists.py" --root "$ROOT" --work "$WORK/lists"
}

timed() {
  local section=${1:-all}
  if [ "$WORKER" = none ]; then
    WORK="$WORK" OUT="$OUT" REPO="$REPO" bash "$DIR/run-timed.sh" "$section"
  else
    "$WORKER" lease run --kind gate --label speech-model-probe -- \
      env WORK="$WORK" OUT="$OUT" REPO="$REPO" \
      bash "$DIR/run-timed.sh" "$section"
  fi
}

score() {
  PY=/tmp/speech-model-probe-work/ort-venv/bin/python
  "$PY" "$DIR/scripts/score_wer.py" --root "$ROOT" \
    --hyps "$OUT"/wer-ml2-fp32.jsonl "$OUT"/wer-ml2-int8.jsonl "$OUT"/wer-parakeet.jsonl "$WORK"/lists/v4-hyp-all.jsonl
  "$PY" "$DIR/scripts/score-it.py" --repo "$REPO" \
    --hyps "$OUT"/it-ml2-fp32.jsonl "$OUT"/it-ml2-int8.jsonl "$OUT"/it-parakeet.jsonl "$WORK"/lists/v4-hyp-it.jsonl
}

case "${1:-}" in
  build) build ;;
  lists) lists ;;
  timed) shift; timed "$@" ;;
  score) score ;;
  *) echo "usage: $0 {build|lists|timed <section>|score}" >&2; exit 2 ;;
esac
