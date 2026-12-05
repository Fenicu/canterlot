#!/usr/bin/env python3
"""Распознать список utterances GigaAM-v4 (авторский PyTorch-путь, CPU).

Окружение: V4_VENV/bin/python с torch CPU, transformers<5, sentencepiece,
torchaudio. Модель: V4_MODEL — каталог ревизии rnnt (modeling_gigaam.py,
model.safetensors, токенизаторы). Холодная загрузка замеряется отдельно:
первая фраза в списке — прогрев и в итоги не идёт? Нет: идёт, помечается.

Использование:
  V4_VENV=/tmp/.../v4-venv V4_MODEL=<snapshots/9fe3...> \\
    v4-venv/bin/python spikes/speech-model-probe/scripts/v4-transcribe.py \\
      --list <utt_id,wav jsonl> --out <hyp.jsonl> --threads 8 [--head e2e]
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--list", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--threads", type=int, default=8)
    parser.add_argument("--head", default="e2e")
    args = parser.parse_args()

    sys.path.insert(0, os.environ["V4_MODEL"])
    import torch

    torch.set_num_threads(args.threads)
    torch.set_num_interop_threads(args.threads)

    t0 = time.perf_counter()
    from modeling_gigaam import GigaAMModel

    model = GigaAMModel.from_pretrained(
        "ai-sage/GigaAM-v4", revision="rnnt", trust_remote_code=True
    )
    model.eval()
    load_s = time.perf_counter() - t0
    print(f"load: {load_s:.1f} s (threads={args.threads})", flush=True)
    try:
        import resource

        print(f"rss_after_load: {resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024:.0f} MiB")
    except ImportError:
        pass

    rows = [json.loads(line) for line in args.list.read_text().splitlines() if line.strip()]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    total_audio = 0.0
    total_dec = 0.0
    with args.out.open("w") as out:
        for i, row in enumerate(rows):
            t1 = time.perf_counter()
            with torch.inference_mode():
                try:
                    res = model.transcribe(row["wav"])
                except ValueError:
                    res = model.transcribe_longform(row["wav"])
                    if not isinstance(res, dict):
                        res = {args.head: res}
            dt = time.perf_counter() - t1
            total_dec += dt
            import soundfile as sf

            info = sf.info(row["wav"])
            total_audio += info.duration
            text = res[args.head].text if args.head in res else list(res.values())[0].text
            out.write(json.dumps({"utt_id": row["utt_id"], "text": text, "decode_s": round(dt, 3)}) + "\n")
            if (i + 1) % 50 == 0:
                print(f"{i + 1}/{len(rows)} rtf={total_dec / max(total_audio, 1e-9):.3f}", flush=True)
    print(f"done: {len(rows)} utt, audio={total_audio:.1f} s, rtf={total_dec / max(total_audio, 1e-9):.3f}")
    print(f"peak_rss_MiB: see /usr/bin/time -v (this script does not track peak)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
