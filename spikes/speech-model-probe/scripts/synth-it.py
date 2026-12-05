#!/usr/bin/env python3
"""Озвучить it-phrases.txt голосом Piper (ruslan-medium) в 16 кГц моно.

Запуск из корня репозитория:
  PIPER_BIN=<путь к python с piper-tts> PIPER_VOICE=<...ru_RU-ruslan-medium.onnx> \
    python3 spikes/speech-model-probe/scripts/synth-it.py --work <каталог>

Аудио не коммитится: каталог --work лежит вне репозитория.
"""
from __future__ import annotations

import argparse
import subprocess
import wave
from pathlib import Path


def main() -> int:
    import os

    parser = argparse.ArgumentParser()
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--repo", type=Path, required=True)
    args = parser.parse_args()
    piper_bin = Path(os.environ["PIPER_BIN"])
    voice = Path(os.environ["PIPER_VOICE"])
    out_dir = args.work / "it-audio"
    out_dir.mkdir(parents=True, exist_ok=True)

    phrases = (args.repo / "spikes/speech-model-probe/it-phrases.txt").read_text().splitlines()
    phrases = [p for p in phrases if p.strip()]
    for i, phrase in enumerate(phrases):
        raw = out_dir / f"it_{i:02d}_22k.wav"
        final = out_dir / f"it_{i:02d}.wav"
        if final.exists():
            continue
        subprocess.run(
            [str(piper_bin), "-m", "piper", "--model", str(voice),
             "--output_file", str(raw)],
            input=phrase + "\n",
            text=True,
            check=True,
            capture_output=True,
        )
        subprocess.run(
            ["ffmpeg", "-y", "-v", "error", "-i", str(raw),
             "-ar", "16000", "-ac", "1", "-sample_fmt", "s16", str(final)],
            check=True,
        )
        raw.unlink()
    # Длительности для отчёта.
    total = 0.0
    for wav_path in sorted(out_dir.glob("it_*.wav")):
        with wave.open(str(wav_path), "rb") as wav:
            total += wav.getnframes() / wav.getframerate()
    print(f"{len(phrases)} phrases, {total:.1f} s total")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
