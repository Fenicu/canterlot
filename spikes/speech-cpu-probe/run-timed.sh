#!/usr/bin/env bash
# Таймируемые замеры CPU-диктовки. Запускать только целиком под одним gate-lease:
#   canterlot-worker lease run --kind gate --label speech-cpu-bench -- bash run-timed.sh <section>
# Секции: base, stream, wer, serve, all.
set -u

WORK=${WORK:-/tmp/speech-cpu-probe/work}
OUT=${OUT:-$WORK/results}
BIN=${BIN:-/tmp/cargo-ds-speech-cpu/release/canterlot-speech-base}
STREAM=${STREAM:-/tmp/cargo-ds-speech-cpu/release/canterlot-speech-stream}
ORT_CPU=${ORT_CPU:-/tmp/speech-cpu-probe/ort-cpu/libonnxruntime.so.1.23.2}
ORT_GPU=${ORT_GPU:-/tmp/speech-cpu-probe/ort/libonnxruntime.so.1.23.2}
MODEL=${MODEL:-/tmp/speech-cpu-probe/gigaam-ml2-s320}
INT8=${INT8:-/tmp/speech-cpu-probe/int8-pkg}
VAD=${VAD:-/tmp/speech-cpu-probe/vad/silero-vad-v6.2.gguf}
THREADS=${THREADS:-"1 2 4 8 16"}
REPS=${REPS:-3}
mkdir -p "$OUT"

quiet() {
  echo "load1=$(cut -d' ' -f1 /proc/loadavg) nproc=$(nproc) $*"
}

cfg() {
  local path=$1 threads=$2 ort=$3 model=$4 sha=$5
  cat >"$path" <<EOF
device = "cpu"
threads = $threads
cache_dir = "cache"
idle_unload = "30m"
socket = "$WORK/speech-$threads.sock"
[asr]
model_dir = "$model"
manifest_sha256 = "$sha"
onnxruntime = "$ort"
language = "auto"
[vad]
path = "$VAD"
sha256 = "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6"
EOF
}

FP32_SHA=f1f75be0f3321b067c6576ac3ac9f0ebd4d02ca1e397706de229df0fc1efba86
INT8_SHA=a26d7ca81cbad2eaa7acf54318157e00e241cad690f093646b7fc106bdfa283d

section_base() {
  quiet "base start"
  for t in $THREADS; do
    cfg "$WORK/base-$t.toml" "$t" "$ORT_CPU" "$MODEL" "$FP32_SHA"
    for r in $(seq 1 "$REPS"); do
      quiet "fp32 bench threads=$t rep=$r"
      "$BIN" bench --config "$WORK/base-$t.toml" --list "$WORK/clips.jsonl" \
        --out "$OUT/fp32-bench-t$t-r$r.jsonl" --repeat 3 2>"$OUT/fp32-bench-t$t-r$r.err" || true
    done
  done
  for t in $THREADS; do
    for clip in short medium long; do
      for r in $(seq 1 "$REPS"); do
        quiet "fp32 probe $clip threads=$t rep=$r"
        "$BIN" probe --config "$WORK/base-$t.toml" --wav "$WORK/clips/$clip.wav" \
          --realtime --json >"$OUT/fp32-probe-$clip-t$t-r$r.jsonl" 2>"$OUT/fp32-probe-$clip-t$t-r$r.err" || true
      done
    done
  done
}

section_stream() {
  quiet "stream start"
  for t in $THREADS; do
    cfg "$WORK/base-$t.toml" "$t" "$ORT_CPU" "$MODEL" "$FP32_SHA"
  done
  for t in $THREADS; do
    for r in $(seq 1 "$REPS"); do
      quiet "fp32 stream medium threads=$t rep=$r"
      "$STREAM" probe --config "$WORK/base-$t.toml" --wav "$WORK/clips/medium.wav" \
        --realtime --json >"$OUT/fp32-stream-t$t-r$r.jsonl" 2>"$OUT/fp32-stream-t$t-r$r.err" || true
    done
  done
  for t in $THREADS; do
    cfg "$WORK/int8-$t.toml" "$t" "$ORT_CPU" "$INT8" "$INT8_SHA"
    for r in $(seq 1 "$REPS"); do
      quiet "int8 stream medium threads=$t rep=$r"
      "$STREAM" probe --config "$WORK/int8-$t.toml" --wav "$WORK/clips/medium.wav" \
        --realtime --json >"$OUT/int8-stream-t$t-r$r.jsonl" 2>"$OUT/int8-stream-t$t-r$r.err" || true
    done
  done
  for t in $THREADS; do
    for r in $(seq 1 "$REPS"); do
      quiet "int8 bench threads=$t rep=$r"
      "$BIN" bench --config "$WORK/int8-$t.toml" --list "$WORK/clips.jsonl" \
        --out "$OUT/int8-bench-t$t-r$r.jsonl" --repeat 3 2>"$OUT/int8-bench-t$t-r$r.err" || true
    done
  done
  # Две диктовки сразу на одном хосте: два процесса, каждый со своим движком.
  for r in $(seq 1 "$REPS"); do
    quiet "two int8 dictations rep=$r"
    "$STREAM" probe --config "$WORK/int8-8.toml" --wav "$WORK/clips/medium.wav" \
      --realtime --json >"$OUT/int8-two-a-r$r.jsonl" 2>"$OUT/int8-two-a-r$r.err" &
    local a=$!
    "$STREAM" probe --config "$WORK/int8-8.toml" --wav "$WORK/clips/medium.wav" \
      --realtime --json >"$OUT/int8-two-b-r$r.jsonl" 2>"$OUT/int8-two-b-r$r.err" &
    local b=$!
    wait "$a"; wait "$b"
  done
}

section_serve() {
  quiet "serve start"
  for device in cpu auto; do
    for ort in cpu gpu; do
      local lib=$ORT_CPU
      [ "$ort" = gpu ] && lib=$ORT_GPU
      local name="serve-$device-$ort"
      cat >"$WORK/$name.toml" <<EOF
device = "$device"
threads = 8
cache_dir = "cache"
idle_unload = "30m"
socket = "$WORK/$name.sock"
[asr]
model_dir = "$MODEL"
manifest_sha256 = "$FP32_SHA"
onnxruntime = "$lib"
language = "auto"
[vad]
path = "$VAD"
sha256 = "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6"
EOF
      rm -f "$WORK/$name.sock"
      quiet "$name start"
      local started=$(date +%s%N)
      "$BIN" serve --config "$WORK/$name.toml" >"$OUT/$name.log" 2>&1 &
      local pid=$!
      local ok=0
      for _ in $(seq 1 600); do
        [ -S "$WORK/$name.sock" ] && break
        sleep 0.1
      done
      local up=$(( ($(date +%s%N) - started) / 1000000 ))
      python3 "$(dirname "$0")/scripts/warm-health.py" "$WORK/$name.sock" 180 >"$OUT/$name.health.json" && ok=1
      echo "$name socket_ms=$up $(cat "$OUT/$name.health.json")" | tee "$OUT/$name.ready.txt"
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      rm -f "$WORK/$name.sock"
    done
  done
}

section_wer() {
  quiet "wer start"
  for t in ${WER_THREADS:-8}; do
    cfg "$WORK/base-$t.toml" "$t" "$ORT_CPU" "$MODEL" "$FP32_SHA"
    cfg "$WORK/int8-$t.toml" "$t" "$ORT_CPU" "$INT8" "$INT8_SHA"
    for set in fleurs_ru golos_farfield podlodka; do
      for kind in fp32 int8; do
        local cfgfile=$WORK/base-$t.toml
        [ "$kind" = int8 ] && cfgfile=$WORK/int8-$t.toml
        quiet "$kind wer $set threads=$t"
        "$BIN" bench --config "$cfgfile" --list "$WORK/wer-$set.jsonl" \
          --out "$OUT/wer-$kind-$set.jsonl" --repeat 1 2>"$OUT/wer-$kind-$set.err" || true
      done
    done
  done
}

case "${1:-all}" in
  base) section_base ;;
  stream) section_stream ;;
  serve) section_serve ;;
  wer) section_wer ;;
  all) section_serve; section_base; section_stream; section_wer ;;
  *) echo "unknown section $1" >&2; exit 2 ;;
esac
