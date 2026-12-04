#!/usr/bin/env python3
"""Подготовить клипы и списки уттераций для замеров.

Короткий и средний клипы берутся из FLEURS по длительности, длинный — склейка
трёх средних. Для WER: FLEURS и Golos farfield — равномерная выборка 300
уттераций, Podlodka — все 20.
"""

from __future__ import annotations

import argparse
import json
import wave
from pathlib import Path


def duration(path: Path) -> float:
    with wave.open(str(path), "rb") as wav:
        return wav.getnframes() / wav.getframerate()


def read(path: Path):
    with wave.open(str(path), "rb") as wav:
        return wav.getparams(), wav.readframes(wav.getnframes())


def write(path: Path, parts: list[Path]) -> None:
    params, _ = read(parts[0])
    with wave.open(str(path), "wb") as wav:
        wav.setparams(params)
        for part in parts:
            wav.writeframes(read(part)[1])


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, default=Path("/tmp/speech-cpu-probe"))
    parser.add_argument("--work", type=Path, default=Path("/tmp/speech-cpu-probe/work"))
    args = parser.parse_args()
    root, work = args.root, args.work
    clips = work / "clips"
    clips.mkdir(parents=True, exist_ok=True)

    audio = sorted((root / "datasets/audio/fleurs_ru").glob("*.wav"))
    info = sorted((duration(path), path) for path in audio)
    short = [item for item in info if 3.2 <= item[0] <= 4.8]
    medium = [item for item in info if 10.5 <= item[0] <= 14.5]
    assert short and medium, "no FLEURS clips in the duration ranges"
    short_pick = short[len(short) // 2][1]
    medium_pick = [item[1] for item in medium[len(medium) // 2 : len(medium) // 2 + 3]]
    write(clips / "short.wav", [short_pick])
    write(clips / "medium.wav", [medium_pick[0]])
    write(clips / "long.wav", medium_pick)

    rows = [
        {"utt_id": name, "wav": str(clips / f"{name}.wav")}
        for name in ("short", "medium", "long")
    ]
    (work / "clips.jsonl").write_text("\n".join(json.dumps(row) for row in rows) + "\n")

    for name in ("fleurs_ru", "golos_farfield", "podlodka"):
        manifest = root / f"datasets/manifests/{name}__test.jsonl"
        items = [json.loads(line) for line in manifest.read_text().splitlines() if line.strip()]
        count = min(300, len(items))
        indices = [round(i * (len(items) - 1) / (count - 1)) for i in range(count)] if count > 1 else [0]
        picked = [items[index] for index in indices]
        out = []
        for item in picked:
            wav = Path(item["wav"]).name
            out.append({"utt_id": item["utt_id"], "wav": str(root / f"datasets/audio/{name}/{wav}")})
        (work / f"wer-{name}.jsonl").write_text("\n".join(json.dumps(row) for row in out) + "\n")
        print(f"{name}: {len(out)} utterances")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
