#!/usr/bin/env python3
"""Свести замеры probe/bench в таблицы."""
import glob
import json
import os
import re
import statistics
import sys

OUT = sys.argv[1] if len(sys.argv) > 1 else "/tmp/speech-cpu-probe/work/results"


def pct(values, p):
    if not values:
        return None
    s = sorted(values)
    k = (len(s) - 1) * p / 100
    lo, hi = int(k), min(int(k) + 1, len(s) - 1)
    return s[lo] + (s[hi] - s[lo]) * (k - lo)


def load_jsons(pattern):
    rows = []
    for path in sorted(glob.glob(os.path.join(OUT, pattern))):
        for line in open(path, encoding="utf-8"):
            line = line.strip()
            if line:
                rows.append(json.loads(line))
    return rows


def probe_table(prefix):
    for t in [1, 2, 4, 8, 16]:
        for clip in ["short", "medium", "long"]:
            finals, loads, decodes, rss, segments, audio = [], [], [], [], [], []
            for path in glob.glob(os.path.join(OUT, f"{prefix}-probe-{clip}-t{t}-r*.jsonl")):
                rows = [json.loads(l) for l in open(path) if l.strip()]
                load = next(r for r in rows if r.get("event") == "load")
                summ = next(r for r in rows if r.get("event") == "summary")
                loads.append(load["cold_load_ms"])
                finals.append(summ["final_latency_ms"])
                decodes.append(summ["commit_decode_ms"]["p50"])
                rss.append(summ["peak_rss_mib"])
                segments.append(summ["segments"])
                audio.append(summ["audio_ms"])
            if finals:
                print(f"PROBE {prefix} t={t:<2} {clip:<6} load={statistics.median(loads):.0f} "
                      f"final_med={statistics.median(finals):.0f} final_p90={pct(finals,90):.0f} "
                      f"commit_med={statistics.median(decodes):.0f} seg={statistics.median(segments):.0f} "
                      f"rss={max(rss)} audio={audio[0]}")


def bench_table(prefix):
    for t in [1, 2, 4, 8, 16]:
        by_clip = {}
        loads, rss, cores, rtf = [], [], [], []
        for path in glob.glob(os.path.join(OUT, f"{prefix}-bench-t{t}-r*.jsonl")):
            rows = [json.loads(l) for l in open(path) if l.strip()]
            load = next(r for r in rows if r.get("event") == "load")
            summ = next(r for r in rows if r.get("event") == "summary")
            loads.append(load["cold_load_ms"])
            rss.append(summ["peak_rss_mib"])
            cores.append(summ["cores"])
            rtf.append(summ["rtf"])
            for r in rows:
                if "utt_id" in r and r.get("rep") == 0:
                    by_clip.setdefault(r["utt_id"], []).append(
                        (r["decode_ms"], r["decode_ms"] / r["audio_ms"])
                    )
        if loads:
            clips = " ".join(
                f"{k}={statistics.median(x[0] for x in v):.0f}ms/RTF{statistics.median(x[1] for x in v):.3f}"
                for k, v in sorted(by_clip.items())
            )
            print(f"BENCH {prefix} t={t:<2} load={statistics.median(loads):.0f} "
                  f"rss={max(rss)} cores_med={statistics.median(cores):.2f} "
                  f"cores_p90={pct(cores,90):.2f} rtf_med={statistics.median(rtf):.3f} {clips}")


def stream_table(prefix):
    for t in [1, 2, 4, 8, 16]:
        steps, step90, finals, loads, rss, delays = [], [], [], [], [], []
        for path in glob.glob(os.path.join(OUT, f"{prefix}-stream-t{t}-r*.jsonl")):
            rows = [json.loads(l) for l in open(path) if l.strip()]
            if not rows:
                continue
            load = next((r for r in rows if r.get("event") == "load"), None)
            summ = next((r for r in rows if r.get("event") == "summary"), None)
            if not load or not summ:
                continue
            loads.append(load["cold_load_ms"])
            steps.append(summ["stream_step_ms"]["p50"])
            step90.append(summ["stream_step_ms"]["p90"])
            finals.append(summ["final_latency_ms"])
            rss.append(summ["peak_rss_mib"])
            delays.append(summ["tentative_delay_ms"]["p90"])
        if steps:
            print(f"STREAM {prefix} t={t:<2} load={statistics.median(loads):.0f} "
                  f"step_p50_med={statistics.median(steps):.0f} step_p90_med={statistics.median(step90):.0f} "
                  f"step_p90_max={max(step90)} final_med={statistics.median(finals):.0f} "
                  f"word_delay_p90_med={statistics.median(delays):.0f} rss={max(rss)}")


if __name__ == "__main__":
    for p in ["fp32", "int8"]:
        bench_table(p)
    for p in ["fp32"]:
        probe_table(p)
    for p in ["fp32", "int8"]:
        stream_table(p)
