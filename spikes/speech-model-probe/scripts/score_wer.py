#!/usr/bin/env python3
"""Посчитать WER по правилам gpu-hyp/results.json для трёх моделей.

Нормализация как в spikes/speech-cpu-probe/scripts/score-wer.py: нижний
регистр, ё→е, пунктуация в пробелы (дефис внутри слова живёт), цифры —
num2words (raw_words). Входы — jsonl гипотез {utt_id, text}, выход — таблица.
"""
from __future__ import annotations

import argparse
import json
import re
import unicodedata
from pathlib import Path

from num2words import num2words


def norm(text):
    text = text.lower().replace("ё", "е")
    out = []
    for ch in text:
        if ch == "-" or ch == "'":
            out.append(ch)
        elif unicodedata.category(ch).startswith("P"):
            out.append(" ")
        else:
            out.append(ch)
    text = "".join(out)
    text = re.sub(r"\d+", lambda m: num2words(int(m.group()), lang="ru"), text)
    return " ".join(text.split())


def wer(ref, hyp):
    r = norm(ref).split()
    h = norm(hyp).split()
    prev = list(range(len(h) + 1))
    for i, rw in enumerate(r, 1):
        cur = [i]
        for j, hw in enumerate(h, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (rw != hw)))
        prev = cur
    return prev[-1], len(r)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--hyps", nargs="+", required=True)
    args = parser.parse_args()
    refs = {}
    for name in ("fleurs_ru", "golos_farfield", "podlodka"):
        manifest = args.root / f"datasets/manifests/{name}__test.jsonl"
        for line in manifest.read_text().splitlines():
            if line.strip():
                row = json.loads(line)
                refs[(name, row["utt_id"])] = row["ref"]
    by_set: dict[str, dict[str, str]] = {}
    for name in ("fleurs_ru", "golos_farfield", "podlodka"):
        by_set[name] = {u: r for (s, u), r in refs.items() if s == name}

    for hyp_path in args.hyps:
        hyps = {}
        for line in Path(hyp_path).read_text().splitlines():
            if line.strip():
                row = json.loads(line)
                hyps[row["utt_id"]] = row.get("text", "")
        print(f"== {Path(hyp_path).name}")
        for name, ref_map in by_set.items():
            ids = [u for u in hyps if (name, u) in ref_map or u in ref_map]
            if not ids:
                ids = [u for u in ref_map if u in hyps]
            e = n = s = 0
            for uid in ids:
                if uid not in ref_map or uid not in hyps:
                    continue
                de, dn = wer(ref_map[uid], hyps[uid])
                e += de
                n += dn
                s += 1
            print(f"  {name}: WER={e / max(n, 1):.4f} ({e}/{n}, {s} utt)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
