#!/usr/bin/env bash
# Таймируемые замеры. Запускать только целиком под одним gate-lease
# (run.sh timed это делает): canterlot-worker lease run --kind gate ...
# Секции: clips, wer, all.
set -u

WORK=${WORK:-/tmp/speech-model-probe-work}
OUT=${OUT:-$WORK/results}
REPO=${REPO:-$(git rev-parse --show-toplevel)}
BIN=${BIN:-$WORK/cargo-current/release/canterlot-speech}
OLD_BIN=${OLD_BIN:-$WORK/cargo-parakeet/release/canterlot-speech}
OLD_BENCH=${OLD_BENCH:-$WORK/cargo-parakeet/release/examples/bench_old}
ORT=${ORT:-$WORK/ort-venv/lib/python3.12/site-packages/onnxruntime/capi/libonnxruntime.so.1.23.2}
FP32=${FP32:-/tmp/speech-model-probe/gigaam-ml2-s320}
INT8=${INT8:-$WORK/int8-pkg}
VADP=${VADP:-$WORK/silero-vad-v6.2.gguf}
FP32_SHA=f1f75be0f3321b067c6576ac3ac9f0ebd4d02ca1e397706de229df0fc1efba86
INT8_SHA=c9cfc39f99ae1911312dc22c274e7e908c99f7f0c495ce451a6194d627ae8bd1
VAD_SHA=0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6
THREADS=${THREADS:-"4 8"}
REPS=${REPS:-3}
mkdir -p "$OUT"

quiet() {
  echo "load1=$(cut -d' ' -f1 /proc/loadavg) nproc=$(nproc) $*"
}

ml2_cfg() {
  local path=$1 threads=$2 model=$3 sha=$4
  if [ "$model" = "$INT8" ]; then
    cat >"$path" <<EOF
socket = "$WORK/speech-$threads.sock"
device = "cpu"
threads = $threads
idle_unload = "30m"
[asr]
model_dir = "$FP32"
manifest_sha256 = "$FP32_SHA"
cpu_model_dir = "$INT8"
cpu_manifest_sha256 = "$INT8_SHA"
onnxruntime = "$ORT"
language = "ru"
[vad]
path = "$VADP"
sha256 = "$VAD_SHA"
EOF
  else
    cat >"$path" <<EOF
socket = "$WORK/speech-$threads.sock"
device = "cpu"
threads = $threads
idle_unload = "30m"
[asr]
model_dir = "$model"
manifest_sha256 = "$sha"
onnxruntime = "$ORT"
language = "ru"
[vad]
path = "$VADP"
sha256 = "$VAD_SHA"
EOF
  fi
}

parakeet_cfg() {
  local path=$1 threads=$2
  cat >"$path" <<EOF
socket = "$WORK/parakeet-$threads.sock"
device = "cpu"
threads = $threads
idle_unload = "5m"
[model]
path = "$WORK/parakeet-tdt-0.6b-v3-Q8_0.gguf"
sha256 = "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7"
[vad]
path = "$VADP"
sha256 = "$VAD_SHA"
EOF
}

has_summary() {
  [ -f "$1" ] && grep -q '"event":"summary"' "$1"
}

section_clips() {
  quiet "clips start"
  for t in $THREADS; do
    ml2_cfg "$WORK/ml2-fp32-$t.toml" "$t" "$FP32" "$FP32_SHA"
    ml2_cfg "$WORK/ml2-int8-$t.toml" "$t" "$INT8" "$INT8_SHA"
    parakeet_cfg "$WORK/parakeet-$t.toml" "$t"
    for clip in short medium long; do
      for r in $(seq 1 "$REPS"); do
        if ! has_summary "$OUT/ml2-fp32-$clip-t$t-r$r.jsonl"; then
          quiet "ml2-fp32 probe $clip threads=$t rep=$r"
          "$BIN" probe --config "$WORK/ml2-fp32-$t.toml" --wav "$WORK/lists/clips/$clip.wav" \
            --realtime --json >"$OUT/ml2-fp32-$clip-t$t-r$r.jsonl" 2>"$OUT/ml2-fp32-$clip-t$t-r$r.err" || true
        fi
        if ! has_summary "$OUT/ml2-int8-$clip-t$t-r$r.jsonl"; then
          quiet "ml2-int8 probe $clip threads=$t rep=$r"
          "$BIN" probe --config "$WORK/ml2-int8-$t.toml" --wav "$WORK/lists/clips/$clip.wav" \
            --realtime --json >"$OUT/ml2-int8-$clip-t$t-r$r.jsonl" 2>"$OUT/ml2-int8-$clip-t$t-r$r.err" || true
        fi
        if ! has_summary "$OUT/parakeet-$clip-t$t-r$r.jsonl"; then
          quiet "parakeet probe $clip threads=$t rep=$r"
          "$OLD_BIN" probe --config "$WORK/parakeet-$t.toml" --wav "$WORK/lists/clips/$clip.wav" \
            --realtime --json >"$OUT/parakeet-$clip-t$t-r$r.jsonl" 2>"$OUT/parakeet-$clip-t$t-r$r.err" || true
        fi
      done
    done
  done
}

strip_bench() {
  # bench пишет служебные строки event=load/summary: оставить только гипотезы.
  grep -v '"event"' "$1" > "$2" || true
}

section_wer() {
  quiet "wer start"
  ml2_cfg "$WORK/ml2-fp32-8.toml" 8 "$FP32" "$FP32_SHA"
  ml2_cfg "$WORK/ml2-int8-8.toml" 8 "$INT8" "$INT8_SHA"
  parakeet_cfg "$WORK/parakeet-8.toml" 8
  for set in fleurs_ru golos_farfield podlodka; do
    quiet "ml2-fp32 wer $set"
    "$BIN" bench --config "$WORK/ml2-fp32-8.toml" --list "$WORK/lists/wer-$set.jsonl" \
      --out "$OUT/wer-ml2-fp32-$set.jsonl" --repeat 1 2>"$OUT/wer-ml2-fp32-$set.err" || true
    quiet "ml2-int8 wer $set"
    "$BIN" bench --config "$WORK/ml2-int8-8.toml" --list "$WORK/lists/wer-$set.jsonl" \
      --out "$OUT/wer-ml2-int8-$set.jsonl" --repeat 1 2>"$OUT/wer-ml2-int8-$set.err" || true
    quiet "parakeet wer $set"
    "$OLD_BENCH" "$WORK/parakeet-8.toml" "$WORK/lists/wer-$set.jsonl" \
      "$OUT/wer-parakeet-$set.jsonl" 2>"$OUT/wer-parakeet-$set.err" || true
  done
  cat "$OUT"/wer-ml2-fp32-fleurs_ru.jsonl "$OUT"/wer-ml2-fp32-golos_farfield.jsonl "$OUT"/wer-ml2-fp32-podlodka.jsonl | grep -v '"event"' > "$OUT/wer-ml2-fp32.jsonl"
  cat "$OUT"/wer-ml2-int8-fleurs_ru.jsonl "$OUT"/wer-ml2-int8-golos_farfield.jsonl "$OUT"/wer-ml2-int8-podlodka.jsonl | grep -v '"event"' > "$OUT/wer-ml2-int8.jsonl"
  cat "$OUT"/wer-parakeet-*.jsonl > "$OUT/wer-parakeet.jsonl"
  quiet "ml2-fp32 IT"
  "$BIN" bench --config "$WORK/ml2-fp32-8.toml" --list "$WORK/lists/it.jsonl" \
    --out "$OUT/it-ml2-fp32-raw.jsonl" --repeat 1 2>"$OUT/it-ml2-fp32.err" || true
  strip_bench "$OUT/it-ml2-fp32-raw.jsonl" "$OUT/it-ml2-fp32.jsonl"
  quiet "ml2-int8 IT"
  "$BIN" bench --config "$WORK/ml2-int8-8.toml" --list "$WORK/lists/it.jsonl" \
    --out "$OUT/it-ml2-int8-raw.jsonl" --repeat 1 2>"$OUT/it-ml2-int8.err" || true
  strip_bench "$OUT/it-ml2-int8-raw.jsonl" "$OUT/it-ml2-int8.jsonl"
  quiet "parakeet IT"
  "$OLD_BENCH" "$WORK/parakeet-8.toml" "$WORK/lists/it.jsonl" \
    "$OUT/it-parakeet.jsonl" 2>"$OUT/it-parakeet.err" || true
}

section_v4() {
  quiet "v4 start"
  : "${V4_MODEL:?V4_MODEL env must point at the v4 rnnt snapshot dir}"
  export V4_MODEL
  V4PY=$WORK/v4-venv/bin/python
  for t in $THREADS; do
    quiet "v4 stream fp32 threads=$t"
    "$V4PY" "$REPO/spikes/speech-model-probe/scripts/v4-stream-bench.py" \
      --onnx "$WORK/v4-onnx-320" --wav "$WORK/lists/clips/medium.wav" --threads "$t" \
      >"$OUT/v4-stream-fp32-t$t.log" 2>&1 || true
    quiet "v4 stream int8 threads=$t"
    "$V4PY" "$REPO/spikes/speech-model-probe/scripts/v4-stream-bench.py" \
      --onnx "$WORK/v4-onnx-320" --wav "$WORK/lists/clips/medium.wav" --threads "$t" \
      --quantized-step "$WORK/v4-onnx-320/rnnt_dynamic_stream_step.int8x.onnx" \
      >"$OUT/v4-stream-int8-t$t.log" 2>&1 || true
  done
}

section_v4rss() {
  # Чистый ORT-замер v4 (без torch в процессе): мел дампится заранее торч-скриптом.
  quiet "v4rss start"
  : "${V4_MODEL:?V4_MODEL env must point at the v4 rnnt snapshot dir}"
  export V4_MODEL
  if [ ! -f "$WORK/lists/long-mel.npy" ]; then
    quiet "v4 mel dump"
    "$WORK/v4-venv/bin/python" - "$WORK/lists/clips/long.wav" "$WORK/lists/long-mel.npy" <<'EOF' 2>"$OUT/v4-mel-dump.err" || true
import sys, os, numpy as np, torch
sys.path.insert(0, os.environ["V4_MODEL"])
from modeling_gigaam import GigaAMModel, load_audio
m = GigaAMModel.from_pretrained("ai-sage/GigaAM-v4", revision="rnnt", trust_remote_code=True).eval()
wav = load_audio(sys.argv[1])
with torch.inference_mode():
    feats, lengths = m.model.preprocessor(wav[None], torch.tensor([wav.numel()]))
np.save(sys.argv[2], feats[0].numpy())
print("mel frames:", lengths.item(), flush=True)
EOF
  fi
  ORTPY=$WORK/ort-venv/bin/python
  for t in $THREADS; do
    for q in fp32 int8; do
      arg="--quantized-step $WORK/v4-onnx-320/rnnt_dynamic_stream_step.int8x.onnx"
      [ "$q" = fp32 ] && arg=""
      # shellcheck disable=SC2086
      quiet "v4 ort $q threads=$t"
      $ORTPY "$REPO/spikes/speech-model-probe/scripts/v4-ort-bench.py" \
        --onnx "$WORK/v4-onnx-320" --mel "$WORK/lists/long-mel.npy" --threads "$t" $arg \
        --out "$OUT/v4-ort-$q-t$t.json" >"$OUT/v4-ort-$q-t$t.log" 2>&1 || true
    done
  done
}

case "${1:-all}" in
  clips) section_clips ;;
  wer) section_wer ;;
  v4) section_v4 ;;
  v4rss) section_v4rss ;;
  gate) section_clips; section_v4; section_v4rss ;;
  all) section_clips; section_wer; section_v4; section_v4rss ;;
  *) echo "unknown section $1" >&2; exit 2 ;;
esac
