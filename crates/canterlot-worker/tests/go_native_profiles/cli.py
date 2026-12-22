#!/usr/bin/python3
import json
import os
from pathlib import Path
import sys


def record(name, row):
    with (bin_dir / (name + ".jsonl")).open("a") as log:
        log.write(json.dumps(row) + "\n")


bin_dir = Path(sys.argv[0]).parent
cli = Path(sys.argv[0]).name
args = sys.argv[1:]
if cli == "codexbar":
    if args in (
        ["usage", "--provider", "opencodego", "--format", "json", "--no-color"],
        ["usage", "--provider", "claude", "--format", "json", "--no-color"],
    ):
        record("legacy", args)
        provider = args[2]
        print(json.dumps([{"provider": provider, "usage": {
            "dataConfidence": "estimated",
            "primary": {"usedPercent": 12.5 if provider == "opencodego" else 60,
                        "windowMinutes": 300, "resetsAt": "2030-01-01T04:05:06.789Z"},
        }}]))
        sys.exit(0)
    record("legacy", args)
    sys.exit(2)

env = {name: os.environ.get(name) for name in (
    "HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
    "XDG_CACHE_HOME", "PI_CODING_AGENT_DIR", "OPENCODE_CONFIG_DIR",
)}
markers = {}
for name in ("HOME", "PI_CODING_AGENT_DIR", "OPENCODE_CONFIG_DIR"):
    if not env[name]:
        continue
    marker = Path(env[name]) / "fixture-login"
    if marker.is_file():
        markers[name] = marker.read_text()
record("harness", {
    "cli": cli,
    "argv": args,
    "cwd": os.getcwd(),
    "env": env,
    "markers": markers,
    "inherited": "CANTERLOT_TEST_INHERITED" in os.environ,
    "provider_key_present": any(name in os.environ for name in (
        "OPENCODE_API_KEY", "OPENCODE_GO_API_KEY",
    )),
})

if args == ["--version"]:
    print({"opencode": "2.6.3", "pi": "1.10.0", "claude": "2.1.326"}[cli])
    sys.exit(0)
sys.exit(2)
