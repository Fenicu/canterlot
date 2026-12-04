#!/usr/bin/env bash
# Замеры CPU-диктовки. Всё, что таймируется, идёт под одним gate-lease.
#
#   ./run.sh build      # собрать base и stream бинарники с патчами замера
#   ./run.sh lists      # нарезать клипы и списки WER
#   ./run.sh int8       # собрать int8-пакет (нужен /tmp/ort-venv)
#   ./run.sh timed all  # serve + base + stream + wer под gate-lease
#   ./run.sh score      # посчитать WER и свести таблицы
set -u

DIR=$(cd "$(dirname "$0")" && pwd)
REPO=$(git -C "$DIR" rev-parse --show-toplevel)
ROOT=${SPEECH_PROBE_ROOT:-/tmp/speech-cpu-probe}
WORK=${WORK:-$ROOT/work}
OUT=${OUT:-$WORK/results}
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/tmp/cargo-ds-speech-cpu}
export CARGO_TARGET_DIR
if [ -z "${PYTHON:-}" ]; then
  if [ -x /tmp/ort-venv/bin/python ]; then PYTHON=/tmp/ort-venv/bin/python; else PYTHON=python3; fi
fi
ORT_CPU=${ORT_CPU:-$ROOT/ort-cpu/libonnxruntime.so.1.23.2}
WORKER=${CANTERLOT_WORKER:-canterlot-worker}
BASE=$CARGO_TARGET_DIR/release/canterlot-speech-base
STREAM=$CARGO_TARGET_DIR/release/canterlot-speech-stream

build() {
  git -C "$REPO" apply "$DIR/patches/bench.patch"
  cargo build --release --manifest-path "$REPO/Cargo.toml" -p canterlot-speech
  cp "$CARGO_TARGET_DIR/release/canterlot-speech" "$BASE"
  git -C "$REPO" apply "$DIR/patches/cpu-stream.patch"
  cargo build --release --manifest-path "$REPO/Cargo.toml" -p canterlot-speech
  cp "$CARGO_TARGET_DIR/release/canterlot-speech" "$STREAM"
  git -C "$REPO" apply -R "$DIR/patches/cpu-stream.patch"
  git -C "$REPO" apply -R "$DIR/patches/bench.patch"
  echo "base:   $BASE"
  echo "stream: $STREAM"
}

lists() {
  "$PYTHON" "$DIR/scripts/make-lists.py" --root "$ROOT" --work "$WORK"
}

int8() {
  "$PYTHON" "$DIR/scripts/build-int8.py" \
    --src "$ROOT/gigaam-ml2-s320" --work "$ROOT/int8-work" --out "$ROOT/int8-pkg"
}

timed() {
  local section=${1:-all}
  if [ "$WORKER" = none ]; then
    WORK="$WORK" OUT="$OUT" BIN="$BASE" STREAM="$STREAM" bash "$DIR/run-timed.sh" "$section"
  else
    "$WORKER" lease run --kind gate --label speech-cpu-bench -- \
      env WORK="$WORK" OUT="$OUT" BIN="$BASE" STREAM="$STREAM" \
      bash "$DIR/run-timed.sh" "$section"
  fi
}

score() {
  "$PYTHON" "$DIR/scripts/score-wer.py" --root "$ROOT" --work "$WORK" --out "$OUT"
  "$PYTHON" "$DIR/scripts/summarize.py" "$OUT"
}

case "${1:-}" in
  build) build ;;
  lists) lists ;;
  int8) int8 ;;
  timed) shift; timed "$@" ;;
  score) score ;;
  *)
    echo "usage: $0 {build|lists|int8|timed <serve|base|stream|wer|all>|score}" >&2
    exit 2
    ;;
esac
