#!/usr/bin/env python3
"""Оценить IT-фразы: WER и доля терминов в usable-форме.

Usable = латинское написание (product подставит или уже готово) либо
кириллическое, которое закроет словарь замен (§10 dictation.md). Таблица
терминов ниже: (латиница, [кириллические варианты]).
"""
from __future__ import annotations

import argparse
import json
import re
import unicodedata
from pathlib import Path

import sys

sys.path.insert(0, str(Path(__file__).parent))
from score_wer import norm, wer  # noqa: E402

# phrase_index -> [(latin, [cyrillic variants])]
TERMS: dict[int, list[tuple[str, list[str]]]] = {
    0: [("main", ["мейн", "майн"]), ("push", ["пуш", "запуш"])],
    1: [("pull request", ["пул реквест", "пулл реквест", "пулреквест"])],
    2: [("nginx", ["нгинкс", "энгинкс", "инжинкс"])],
    3: [("session_spawn", ["сессион спаун", "сешн спаун", "сессия"]), ("bugfix", ["багфикс"])],
    4: [("json", ["джейсон", "джейсан"]), ("docker", ["докер"]), ("compose", ["компоуз", "композ"])],
    5: [("feature", ["фича", "фичер"]), ("oauth", ["оас", "оут", "оф"]), ("rebase", ["ребейз", "рибейз"]), ("main", ["мейн", "майн"])],
    6: [("develop", ["девелоп"]), ("main", ["мейн", "майн"]), ("rebase", ["ребейз", "рибейз"])],
    7: [("force", ["форс"])],
    8: [("git diff", ["гит диф"]), ("readme", ["ридми"])],
    9: [("cargo test", ["карго тест"]), ("canterlot-speech", ["кантерлот"])],
    10: [("docker compose", ["докер компоуз", "докер композ"]), ("worker", ["воркер"])],
    11: [("netconf", ["нетконф"])],
    12: [("vpn", ["впн"])],
    13: [("json", ["джейсон"]), ("session", ["сессия", "сешн"]), ("id", ["айди", "иди"]), ("route", ["роут", "раут"]), ("post", ["пост"])],
    14: [("issue", ["ишью", "ишшу"]), ("pull request", ["пул реквест"])],
    15: [("unit", ["юнит"]), ("session_spawn", ["сессион спаун"])],
    16: [("dockerfile", ["докерфайл"]), ("image", ["имидж"])],
    17: [("nginx", ["нгинкс"]), ("upstream", ["апстрим"])],
    18: [("changelog", ["чейнджлог", "ченджлог"]), ("tag", ["тег"])],
    19: [("make", ["мейк"]), ("lint", ["линт"])],
    20: [("prometheus", ["прометеус", "прометей"])],
    21: [("yaml", ["ямл"]), ("kubectl", ["кубектл", "кубеконтрол"])],
    22: [("cherry-pick", ["черри пик", "черрипик"]), ("hotfix", ["хотфикс"])],
    23: [("git status", ["гит статус"]), ("git log", ["гит лог"])],
    24: [("end-to-end", ["енд ту енд", "энд ту энд"]), ("pwa", ["пва"])],
    25: [("dns", ["днс"]), ("api", ["апи"])],
    26: [("npm install", ["нпм инстал", "нпм инстол"])],
    27: [("base64", ["бейс64", "бейс 64"])],
    28: [("milestone", ["майлстоун"]), ("pull request", ["пул реквест"])],
    29: [("squash", ["сквош"]), ("main", ["мейн", "майн"])],
    30: [("jaeger", ["егерь", "ягер", "джейгер"]), ("service", ["сервис"]), ("worker", ["воркер"])],
    31: [("health check", ["хелсчек", "хелс чек"]), ("dictation", ["диктовка", "диктейшн"])],
    32: [("systemd", ["системди"]), ("canterlot-speech", ["кантерлот"])],
    33: [("artifacts", ["артефакты"]), ("registry", ["реджистри", "реджестри"])],
    34: [("flaky", ["флейки", "флаки"]), ("gate", ["гейт"])],
    35: [("diff", ["диф"]), ("force push", ["форс пуш"])],
    36: [("release", ["релиз"]), ("ship", ["шип"])],
    37: [("staging", ["стейджинг"]), ("production", ["продакшн"]), ("code review", ["код ревью", "кодревью"])],
    38: [("curl", ["курл", "куrl".replace("rl", "рл")]), ("json", ["джейсон"]), ("webhook", ["вебхук"])],
    39: [("latency", ["латенси", "латентность"]), ("grpc", ["грпц", "джи арписи", "джиарписи"]), ("hub", ["хаб"]), ("worker", ["воркер"])],
    40: [("port forwarding", ["порт форвардинг"]), ("postgres", ["постгрес"])],
    41: [("docker volume", ["докер вольюм", "докер волюм"])],
}


def usable(hyp_normed: str, latin: str, variants: list[str]) -> tuple[bool, bool]:
    """Вернуть (latin_hit, usable_hit). Сравнение на нормализованном тексте."""
    text = f" {hyp_normed} "
    lat = f" {latin} "
    if lat in text:
        return True, True
    for var in variants:
        if f" {var} " in text:
            return False, True
    # Подстрока без границ слов (компаунды вроде «мейн» внутри «мейнски»).
    if latin.replace(" ", "") != latin and latin.replace(" ", "") in hyp_normed.replace(" ", ""):
        return True, True
    return False, False


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--hyps", nargs="+", required=True)
    args = parser.parse_args()
    phrases = [
        p for p in (args.repo / "spikes/speech-model-probe/it-phrases.txt").read_text().splitlines() if p.strip()
    ]
    for hyp_path in args.hyps:
        hyps = {}
        for line in Path(hyp_path).read_text().splitlines():
            if line.strip():
                row = json.loads(line)
                hyps[row["utt_id"]] = row.get("text", "")
        tot_e = tot_n = 0
        lat_hit = use_hit = tot_t = 0
        for i, ref in enumerate(phrases):
            hyp = hyps.get(f"it_{i:02d}", "")
            e, n = wer(ref, hyp)
            tot_e += e
            tot_n += n
            for latin, variants in TERMS.get(i, []):
                tot_t += 1
                lh, uh = usable(norm(hyp), latin, variants)
                lat_hit += lh
                use_hit += uh
        print(f"== {Path(hyp_path).name}")
        print(f"  WER={tot_e / max(tot_n, 1):.4f} ({tot_e}/{tot_n}, {len(phrases)} phr)")
        print(f"  latin={lat_hit}/{tot_t}={lat_hit / max(tot_t, 1):.3f} usable={use_hit}/{tot_t}={use_hit / max(tot_t, 1):.3f}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
