import json
import os
from pathlib import Path
import sys


root = Path(__file__).resolve().parent
replay, *args = sys.argv[1:]
markers = {"ordinary-pi", "ready-pi", "other-pi"}


def inside(value):
    path = Path(value).resolve() if value else None
    return path if path and path.is_relative_to(root) else None


def relative(value):
    path = inside(value)
    return str(path.relative_to(root)) if path is not None else None


def flag(name):
    return args[args.index(name) + 1] if name in args else None


def marker(file, keys):
    path = inside(file)
    if path is None or not path.is_file():
        return None
    value = json.loads(path.read_text())
    for key in keys:
        value = value.get(key, {}) if isinstance(value, dict) else None
    return value if isinstance(value, str) and value in markers else None


def record(**values):
    with (root / "receivers.jsonl").open("a") as out:
        out.write(json.dumps(values) + "\n")


env = os.environ
home = env.get("HOME")
agent = inside(flag("--agent-dir") or env.get("PI_CODING_AGENT_DIR"))
login = marker(agent / "auth.json", ("opencode-go", "key")) if agent else None
config = marker(agent / "models.json", ("marker",)) if agent else None
probe = "--no-session" in args
native = agent is not None and agent.parent.parent.name == "pi-native"
private_settings = {}
if native and not probe and agent is not None:
    settings_file = agent / "settings.json"
    if settings_file.is_file():
        private_settings = json.loads(settings_file.read_text())
record(
    op="probe" if probe else "exec", pid=os.getpid(), login=login, config=config,
    paths={name: relative(env.get(name)) for name in (
        "HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
        "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "TMPDIR", "PI_CODING_AGENT_DIR",
    )},
    agent=relative(agent), sessions=relative(flag("--session-dir")),
    resume="--session" in args, api_key_present="OPENCODE_GO_API_KEY" in env,
    inherited="CANTERLOT_TEST_INHERITED" in env,
    no_approve="--no-approve" in args,
    private_settings={
        "auto_compaction": private_settings.get("compaction", {}).get("enabled"),
        "cache_warming": private_settings.get("cacheWarming"),
    },
)

barrier = root / "probe.sock"
if probe and barrier.exists():
    import socket
    with socket.socket(socket.AF_UNIX) as channel:
        channel.connect(str(barrier))
        assert channel.recv(1) == b"+"

if not probe:
    # Pi берёт значение из глобальных настроек с возможным перекрытием проектом.
    if native:
        enabled = private_settings.get("compaction", {}).get("enabled", True)
        work = inside(os.getcwd())
        project = work / ".pi/settings.json" if work is not None else None
        if "--no-approve" not in args and project is not None and project.is_file():
            enabled = json.loads(project.read_text()).get("compaction", {}).get("enabled", enabled)
        fault = root / "fixture-compaction-state"
        value = json.dumps(enabled)
        if fault.is_file():
            replacement, *fallback = fault.read_text().splitlines()
            if fallback:
                fault.write_text("\n".join(fallback))
            else:
                fault.unlink()
            if replacement != "effective":
                value = replacement
        args += ["--fixture-auto-compaction", value]
    os.execv(replay, [replay, *args])

# Та же форма ответов, что у двойника каталога. Пустой вход даёт пустой каталог.
models = [{"provider": "opencode-go", "id": "pi-fixture"}]
if (root / "second-probe-model").is_file():
    models.append({"provider": "opencode-go", "id": "pi-fixture-second"})
model = models[0]
for line in sys.stdin:
    frame = json.loads(line)
    kind = frame["type"]
    record(op=kind, pid=os.getpid())
    if kind == "set_model":
        model = next(candidate for candidate in models if candidate["id"] == frame["modelId"])
    data = {
        "get_available_models": {"models": models if login else []},
        "set_model": model,
        "get_state": {"model": model, "thinkingLevel": "low"},
        "get_available_thinking_levels": {"levels": ["high", "low"]},
    }[kind]
    print(json.dumps({"id": frame["id"], "type": "response",
                      "command": kind, "success": True, "data": data}), flush=True)
