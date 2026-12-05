#!/usr/bin/env python3
"""Тайминг потокового шага GigaAM-v4 в ONNX Runtime CPU (авторский экспорт).

Мел считается один раз торч-препроцессором модели, затем пакеты по 32
мел-кадра (320 мс) гонятся через frontend + step; decoder + joint — один
шаг на пакет (репрезентативно: dominant cost — энкодер). fp32 против
динамического int8 (как quantize-gigaam-cpu.py: только MatMul/Gemm).

Использование:
  V4_VENV... V4_MODEL=... v4-venv/bin/python scripts/v4-stream-bench.py \
    --onnx <каталог экспорта> --wav <medium.wav> --threads 8 [--int8]
"""
from __future__ import annotations

import argparse
import json
import os
import statistics
import sys
import time
from pathlib import Path


def load_mel(wav_path: str):
    import torch

    sys.path.insert(0, os.environ["V4_MODEL"])
    from modeling_gigaam import GigaAMModel, load_audio

    model = GigaAMModel.from_pretrained(
        "ai-sage/GigaAM-v4", revision="rnnt", trust_remote_code=True
    )
    model.eval()
    wav = load_audio(wav_path)
    with torch.inference_mode():
        feats, lengths = model.model.preprocessor(
            wav[None], torch.tensor([wav.numel()], dtype=torch.long)
        )
    mel = feats[0].numpy()
    del model
    return mel


def make_sessions(onnx_dir: Path, threads: int, int8_step: Path | None = None):
    import onnxruntime as ort

    opts = ort.SessionOptions()
    opts.intra_op_num_threads = threads
    opts.inter_op_num_threads = threads
    prefix = "rnnt_dynamic"
    step_path = str(int8_step) if int8_step else str(onnx_dir / f"{prefix}_stream_step.onnx")
    front = ort.InferenceSession(
        str(onnx_dir / f"{prefix}_stream_frontend.onnx"), sess_options=opts, providers=["CPUExecutionProvider"]
    )
    step = ort.InferenceSession(step_path, sess_options=opts, providers=["CPUExecutionProvider"])
    dec = ort.InferenceSession(
        str(onnx_dir / f"{prefix}_e2e_decoder.onnx"), sess_options=opts, providers=["CPUExecutionProvider"]
    )
    joint = ort.InferenceSession(
        str(onnx_dir / f"{prefix}_e2e_joint.onnx"), sess_options=opts, providers=["CPUExecutionProvider"]
    )
    return front, step, dec, joint


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--onnx", type=Path, required=True)
    parser.add_argument("--wav", type=Path, required=True)
    parser.add_argument("--threads", type=int, default=8)
    parser.add_argument("--quantized-step", type=Path, default=None)
    args = parser.parse_args()

    import numpy as np

    mel = load_mel(str(args.wav))
    print(f"mel: {mel.shape}, {mel.dtype}", flush=True)
    front, step, dec, joint = make_sessions(args.onnx, args.threads, args.quantized_step)

    # Стартовые кэши: нули по схеме streaming.json.
    manifest = json.loads((args.onnx / "streaming.json").read_text())
    front_state = [
        np.zeros(s["shape"], dtype=np.float32) for s in manifest["frontend"]["states"]
    ]
    step_state = [np.zeros(s["shape"], dtype=np.float32) for s in manifest["states"]]
    assert len(step_state) == 54, len(step_state)

    PACKET = 32  # мел-кадров на шаг 320 мс
    n_packets = mel.shape[1] // PACKET
    step_ms: list[float] = []
    # Прогрев одним пакетом.
    for it in range(n_packets):
        chunk = mel[:, it * PACKET : (it + 1) * PACKET][None].astype(np.float32)
        lens = np.array([PACKET], dtype=np.int64)
        t0 = time.perf_counter()
        front_inputs = dict(
            [("features", chunk), ("feature_lengths", lens)]
            + [(f"front_{i}", v) for i, v in enumerate(front_state)]
        )
        pre, pre_len, *front_state = front.run(None, front_inputs)
        step_inputs = dict(
            [("features", pre), ("feature_lengths", pre_len),
             ("context_frames", np.array([0], dtype=np.int64)),
             ("position", np.zeros(1, dtype=np.int64)),
             ("cache_valid", np.zeros(1, dtype=np.int64))]
            + [(f"cache_{i}", v) for i, v in enumerate(step_state)]
        )
        enc, enc_len, next_pos, next_valid, *step_state = step.run(None, step_inputs)
        # Один шаг декодера и joint на последнем кадре пакета.
        import numpy as _np

        frame = enc[0, :, -1][None, :, None]  # [1, 768, 1]
        tok = _np.zeros((1, 1), dtype=_np.int64)
        h = _np.zeros((1, 1, 320), dtype=_np.float32)
        c = _np.zeros((1, 1, 320), dtype=_np.float32)
        d, h, c = dec.run(None, {"x": tok, "hi": h, "ci": c})
        joint.run(None, {"enc": frame, "dec": d.transpose(0, 2, 1)})
        dt = (time.perf_counter() - t0) * 1000
        if it > 0:
            step_ms.append(dt)
    step_ms.sort()
    p50 = step_ms[len(step_ms) // 2]
    p90 = step_ms[int(len(step_ms) * 0.9)]
    print(f"packets={n_packets} step_ms p50={p50:.0f} p90={p90:.0f} min={step_ms[0]:.0f}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
