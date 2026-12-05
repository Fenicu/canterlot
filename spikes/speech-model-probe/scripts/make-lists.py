#!/usr/bin/env python3
"""Нарезать клипы short/medium/long и списки WER (300 утт. на набор).

Та же равномерная выборка, что в spikes/speech-cpu-probe: индексы
round(i*(N-1)/(count-1)), поэтому подмножества совпадают с пробой #448.
Пути wav в манифестах указывают на другую машину: берётся только basename.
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
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--work", type=Path, required=True)
    args = parser.parse_args()
    root, work = args.root, args.work
    clips = work / "clips"
    clips.mkdir(parents=True, exist_ok=True)

    audio = sorted((root / "datasets/audio/fleurs_ru").glob("*.wav"))
    info = sorted((duration(path), path) for path in audio)
    short = [item for item in info if 4.0 <= item[0] <= 6.0]
    medium = [item for item in info if 11.0 <= item[0] <= 14.0]
    assert short and len(medium) >= 3, "no clips in the duration ranges"
    short_pick = short[len(short) // 2][1]
    medium_pick = [item[1] for item in medium[len(medium) // 2 : len(medium) // 2 + 3]]
    write(clips / "short.wav", [short_pick])
    write(clips / "medium.wav", [medium_pick[0]])
    write(clips / "long.wav", medium_pick)
    for name in ("short", "medium", "long"):
        print(f"{name}: {duration(clips / f'{name}.wav'):.1f} s")

    rows = [
        {"utt_id": name, "wav": str(clips / f"{name}.wav")}
        for name in ("short", "medium", "long")
    ]
    (work / "clips.jsonl").write_text("\n".join(json.dumps(row) for row in rows) + "\n")

    for name in ("fleurs_ru", "golos_farfield", "podlodka"):
        manifest = root / f"datasets/manifests/{name}__test.jsonl"
        items = [
            json.loads(line) for line in manifest.read_text().splitlines() if line.strip()
        ]
        count = min(300, len(items))
        indices = (
            [round(i * (len(items) - 1) / (count - 1)) for i in range(count)]
            if count > 1
            else [0]
        )
        out = []
        for index in indices:
            item = items[index]
            wav = root / f"datasets/audio/{name}/{Path(item['wav']).name}"
            assert wav.exists(), f"missing {wav}"
            out.append({"utt_id": item["utt_id"], "wav": str(wav)})
        (work / f"wer-{name}.jsonl").write_text(
            "\n".join(json.dumps(row) for row in out) + "\n"
        )
        print(f"{name}: {len(out)} utterances")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
