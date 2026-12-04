#!/usr/bin/env python3
"""WER по правилам gpu-hyp/results.json и сводка CPU/int8 против GPU."""
import argparse
import json
import re
import unicodedata
from pathlib import Path

from num2words import num2words

parser = argparse.ArgumentParser()
parser.add_argument("--root", type=Path, default=Path("/tmp/speech-cpu-probe"))
parser.add_argument("--work", type=Path, default=Path("/tmp/speech-cpu-probe/work"))
parser.add_argument("--out", type=Path, default=Path("/tmp/speech-cpu-probe/work/results"))
args = parser.parse_args()
BASE = args.root
WORK = args.work
OUT = args.out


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
    # Цифры — в слова, как в варианте raw_words из results.json.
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


def refs(path):
    rows = [json.loads(l) for l in open(path) if l.strip()]
    return {r["utt_id"]: r["ref"] for r in rows}


def hyps(path):
    rows = [json.loads(l) for l in open(path) if l.strip()]
    return {r["utt_id"]: r["heads"]["raw"] for r in rows}


def score(ref_map, hyp_map, ids):
    err = words = scored = 0
    for uid in ids:
        if not ref_map.get(uid):
            continue
        e, n = wer(ref_map[uid], hyp_map.get(uid, ""))
        err += e
        words += n
        scored += 1
    return err / max(words, 1), words, scored


def main():
    gpu = hyps(f"{BASE}/gpu-hyp/gigaam_ml2_rnnt.jsonl")
    all_refs = {
        "fleurs_ru": refs(BASE / "datasets/manifests/fleurs_ru__test.jsonl"),
        "golos_farfield": refs(BASE / "datasets/manifests/golos_farfield__test.jsonl"),
        "podlodka": refs(BASE / "datasets/manifests/podlodka__test.jsonl"),
    }
    # Проверка нормы: полные наборы должны дать числа results.json.
    print("check against results.json (full sets):")
    for name, ref in all_refs.items():
        ids = list(ref)
        err, words, scored = score(ref, gpu, ids)
        print(f"  {name}: {err:.4f} on {words} words, {scored} utts")
    print("subset:")
    for name, ref in all_refs.items():
        ids = [json.loads(l)["utt_id"] for l in open(WORK / f"wer-{name}.jsonl")]
        ge, gw, gs = score(ref, gpu, ids)
        print(f"  {name}: gpu {ge:.4f} ({gw} words, {gs} utts)")
        for kind in ["fp32", "int8"]:
            path = OUT / f"wer-{kind}-{name}.jsonl"
            got = {}
            for line in open(path):
                row = json.loads(line)
                if "utt_id" in row:
                    got[row["utt_id"]] = row["text"]
            err, words, scored = score(ref, got, ids)
            print(f"  {name}: {kind} {err:.4f} ({words} words, {scored} utts, {len(got)} hyps)")


if __name__ == "__main__":
    main()
