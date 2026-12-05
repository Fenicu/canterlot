#!/usr/bin/env python3
"""RSS и тайминг v4 в чистом ORT CPU: без torch в процессе.

Мел готовят заранее (scripts/v4-transcribe.py уже грузил торч, либо
numpy-дамп): вход — .npy (64, T) float32. Замеряет RSS после загрузки сессий
(idle) и пик RSS за прогон длинного клипа: покомпонентно поток (frontend +
step + decoder + joint по пакетам 32 кадра) и полный проход (whole encoder +
advance). Процессы на threads 4/8 запускаются отдельно; RSS читается из
/proc/self/status (VmHWM — пик, VmRSS — текущее).

Использование:
  ort-venv/bin/python scripts/v4-ort-bench.py --onnx <каталог> --mel <mel.npy> \\
      --threads 8 [--quantized-step <int8 step>] [--out results.json]
"""
from __future__ import annotations

import argparse
import json
import time
from pathlib import Path


def rss() -> tuple[int, int]:
    cur = peak = 0
    for line in Path("/proc/self/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            cur = int(line.split()[1]) // 1024
        elif line.startswith("VmHWM:"):
            peak = int(line.split()[1]) // 1024
    return cur, peak


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--onnx", type=Path, required=True)
    parser.add_argument("--mel", type=Path, required=True)
    parser.add_argument("--threads", type=int, default=8)
    parser.add_argument("--quantized-step", type=Path, default=None)
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args()
    import numpy as np
    import onnxruntime as ort

    mel = np.load(args.mel).astype(np.float32)
    assert mel.shape[0] == 64, mel.shape

    opts = ort.SessionOptions()
    opts.intra_op_num_threads = args.threads
    opts.inter_op_num_threads = args.threads
    prefix = "rnnt_dynamic"
    t0 = time.perf_counter()
    front = ort.InferenceSession(str(args.onnx / f"{prefix}_stream_frontend.onnx"), sess_options=opts)
    step_path = str(args.quantized_step) if args.quantized_step else str(args.onnx / f"{prefix}_stream_step.onnx")
    step = ort.InferenceSession(step_path, sess_options=opts)
    dec = ort.InferenceSession(str(args.onnx / f"{prefix}_e2e_decoder.onnx"), sess_options=opts)
    joint = ort.InferenceSession(str(args.onnx / f"{prefix}_e2e_joint.onnx"), sess_options=opts)
    whole = ort.InferenceSession(str(args.onnx / f"{prefix}_encoder.onnx"), sess_options=opts)
    advance = ort.InferenceSession(str(args.onnx / f"{prefix}_advance.onnx"), sess_options=opts)
    load_s = time.perf_counter() - t0
    idle_rss, _ = rss()
    print(f"load_s={load_s:.1f} idle_rss_mib={idle_rss} threads={args.threads}", flush=True)

    manifest = json.loads((args.onnx / "streaming.json").read_text())
    front_state = [np.zeros(s["shape"], dtype=np.float32) for s in manifest["frontend"]["states"]]
    step_state = [np.zeros(s["shape"], dtype=np.float32) for s in manifest["states"]]

    PACKET = 32
    n_packets = mel.shape[1] // PACKET
    step_ms: list[float] = []
    for it in range(n_packets):
        chunk = mel[:, it * PACKET : (it + 1) * PACKET][None]
        t1 = time.perf_counter()
        pre, pre_len, *front_state = front.run(
            None,
            dict([("features", chunk), ("feature_lengths", np.array([PACKET]))]
                 + [(f"front_{i}", v) for i, v in enumerate(front_state)]),
        )
        enc, enc_len, next_pos, next_valid, *step_state = step.run(
            None,
            dict([("features", pre), ("feature_lengths", pre_len),
                  ("context_frames", np.array([0])), ("position", np.zeros(1, dtype=np.int64)),
                  ("cache_valid", np.zeros(1, dtype=np.int64))]
                 + [(f"cache_{i}", v) for i, v in enumerate(step_state)]),
        )
        frame = enc[0, :, -1][None, :, None]
        tok = np.zeros((1, 1), dtype=np.int64)
        h = np.zeros((1, 1, 320), dtype=np.float32)
        c = np.zeros((1, 1, 320), dtype=np.float32)
        d, h, c = dec.run(None, {"x": tok, "hi": h, "ci": c})
        joint.run(None, {"enc": frame, "dec": d.transpose(0, 2, 1)})
        dt = (time.perf_counter() - t1) * 1000
        if it > 0:
            step_ms.append(dt)
    step_ms.sort()
    mid_rss, _ = rss()

    # Полный проход: whole + advance на том же меле (пакеты не нужны).
    t1 = time.perf_counter()
    lengths = np.array([mel.shape[1]], dtype=np.int64)
    audio_like = np.zeros((1, 64, mel.shape[1]), dtype=np.float32)
    # whole-граф ждёт features+lengths+context как у экспорта энкодера.
    whole_out = whole.run(
        None,
        {"audio_signal": audio_like, "length": np.array([audio_like.shape[2]]),
         "context_frames": np.array([0])},
    )
    adv = advance.run(None, {"projected": whole_out[1], "lengths": np.array([whole_out[1].shape[2]] * whole_out[1].shape[1])})
    whole_s = time.perf_counter() - t1
    _, peak_rss = rss()

    out = {
        "threads": args.threads,
        "load_s": round(load_s, 1),
        "idle_rss_mib": idle_rss,
        "stream_rss_mib": mid_rss,
        "peak_rss_mib": peak_rss,
        "step_ms": {"n": len(step_ms), "p50": round(step_ms[len(step_ms) // 2], 1),
                    "p90": round(step_ms[int(len(step_ms) * 0.9)], 1)},
        "whole_s": round(whole_s, 2),
        "mel_frames": mel.shape[1],
        "quantized_step": args.quantized_step is not None,
    }
    print(json.dumps(out, indent=1))
    if args.out:
        args.out.write_text(json.dumps(out, indent=1) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
