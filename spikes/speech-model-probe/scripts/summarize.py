#!/usr/bin/env python3
"""Сводная таблица пользовательского вида по probe-JSON и v4-логам.

Читает каталог результатов (run-timed.sh) и печатает медианы трёх повторов:
cold load, final после конца звука, шаг потока p50/p90, пик RSS. v4 — из
v4-ort-*.json (чистый ORT, без torch) и v4-stream-*.log.
"""
from __future__ import annotations

import argparse
import json
import statistics
from pathlib import Path


def med(values):
    values = [v for v in values if v is not None]
    return round(statistics.median(values), 1) if values else None


def clips(out: Path):
    for model in ("ml2-fp32", "ml2-int8", "parakeet"):
        print(f"== {model}")
        for threads in ("4", "8"):
            for clip in ("short", "medium", "long"):
                final, load, s50, s90, lag, rss = [], [], [], [], [], []
                for rep in ("1", "2", "3"):
                    path = out / f"{model}-{clip}-t{threads}-r{rep}.jsonl"
                    if not path.exists():
                        continue
                    rows = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
                    summary = next((r for r in rows if r.get("event") == "summary"), None)
                    if not summary:
                        continue
                    final.append(summary.get("final_latency_ms", summary.get("final_after_audio_ms")))
                    rss.append(summary.get("peak_rss_mib"))
                    step = summary.get("stream_step_ms") or {}
                    if step.get("n"):
                        s50.append(step["p50"])
                        s90.append(step["p90"])
                    lag_info = summary.get("tentative_lag_ms") or {}
                    if lag_info.get("n"):
                        lag.append(lag_info["p90"])
                    load_ev = next((r for r in rows if r.get("event") == "load"), None)
                    if load_ev:
                        load.append(load_ev.get("cold_load_ms"))
                print(f"  t{threads} {clip}: final={med(final)} load={med(load)} "
                      f"step={med(s50)}/{med(s90)} lagp90={med(lag)} rss={med(rss)}")


def v4(out: Path):
    print("== v4 (ORT CPU, без torch)")
    for threads in ("4", "8"):
        for quant in ("fp32", "int8"):
            path = out / f"v4-ort-{quant}-t{threads}.json"
            if not path.exists():
                print(f"  t{threads} {quant}: MISSING")
                continue
            data = json.loads(path.read_text())
            step = data["step_ms"]
            print(f"  t{threads} {quant}: load={data['load_s']} idle={data['idle_rss_mib']} "
                  f"peak={data['peak_rss_mib']} step={step['p50']}/{step['p90']} whole={data['whole_s']}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    clips(args.out)
    v4(args.out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
