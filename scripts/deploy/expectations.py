#!/usr/bin/env python3
"""Требования релиза к воркеру из EXPECT и worker.toml.

Один источник для scripts/deploy/verify.sh и установщика: условные возможности
(claude_histories_v1, codex_multiple_choice_v1, runners_v1, opencode_login_v1) и включённые харнессы.
Печатает только имена и причины; значения конфигурации не читает дальше таблиц.
"""
import os
import sys
import tomllib

CONDITIONAL = set(
    os.environ.get(
        "CONDITIONAL_CAPABILITIES",
        "claude_histories_v1 codex_multiple_choice_v1 opencode_login_v1 runners_v1",
    ).split()
)
REASONS = {
    "claude_histories_v1": "worker.toml has no [claude_code] table, so the worker does not declare it",
    "codex_multiple_choice_v1": "worker.toml has no [codex] table, so the worker does not declare it",
    "runners_v1": "worker.toml has no [[runners.ssh]] entry, so the worker is not a carrier",
    "opencode_login_v1": "the worker declares it only for a supported OpenCode version, which worker.toml does not name",
}


def fail(message):
    print(message, file=sys.stderr)
    return 2


def declared(config, name):
    if name == "claude_histories_v1":
        return isinstance(config.get("claude_code"), dict)
    if name == "codex_multiple_choice_v1":
        return isinstance(config.get("codex"), dict)
    if name == "runners_v1":
        runners = config.get("runners")
        return isinstance(runners, dict) and bool(runners.get("ssh"))
    if name == "opencode_login_v1":
        return False
    raise ValueError(f"unknown conditional capability: {name}")


def main(argv):
    expect = ""
    config_path = ""
    fallback_caps = "claude_histories_v1 path_probe_v1"
    fallback_harnesses = "claude_code codex opencode"
    while argv:
        key = argv.pop(0)
        if key == "--expect":
            expect = argv.pop(0)
        elif key == "--config":
            config_path = argv.pop(0)
        elif key == "--fallback-caps":
            fallback_caps = argv.pop(0)
        elif key == "--fallback-harnesses":
            fallback_harnesses = argv.pop(0)
        else:
            return fail(f"unknown argument {key}")
    if not config_path:
        return fail("--config is required")
    try:
        config = tomllib.load(open(config_path, "rb"))
    except (OSError, tomllib.TOMLDecodeError) as err:
        return fail(f"cannot parse worker config: {type(err).__name__}")

    if not expect or not os.path.isfile(expect):
        source = "fallback"
        caps = fallback_caps
        declared_harnesses = fallback_harnesses
        enabled_harnesses = fallback_harnesses
    else:
        source = expect
        fmt = caps = harnesses = ""
        try:
            lines = open(expect, encoding="utf-8").read().splitlines()
        except OSError as err:
            return fail(f"cannot read {expect}: {err}")
        for line in lines:
            key, sep, value = line.partition("=")
            if not sep:
                continue
            if key == "format":
                fmt = value
            elif key == "capabilities":
                caps = value
            elif key == "harnesses":
                harnesses = value
            else:
                return fail(f"unknown key in {expect}: {key}")
        if fmt != "1":
            return fail(f"unsupported {expect} format '{fmt}' (this toolkit knows format=1)")
        if not caps:
            return fail(f"{expect} declares no capabilities")
        if not all(ch.islower() or ch.isdigit() or ch in "_ " for ch in f"{caps} {harnesses}"):
            return fail(f"{expect} has odd names")
        declared_harnesses = harnesses
        enabled_harnesses = " ".join(
            name
            for name in harnesses.split()
            if isinstance(config.get(name), dict)
            and config.get(name, {}).get("enabled", True) is not False
        )

    if not all(ch.islower() or ch.isdigit() or ch in "_ " for ch in caps):
        return fail(f"bad capability names in {source}")
    kept = []
    dropped = []
    for cap in caps.split():
        if cap in CONDITIONAL and not declared(config, cap):
            dropped.append(f"{cap}|{REASONS[cap]}")
        else:
            kept.append(cap)
    print(f"source={source}")
    print(f"capabilities={' '.join(kept)}")
    print(f"harnesses={enabled_harnesses}")
    print(f"declared_harnesses={declared_harnesses}")
    print(f"declared_capabilities={caps}")
    for item in dropped:
        print(f"dropped={item}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
