import json
import os
from pathlib import Path
import sys


root = Path(__file__).resolve().parent
replay, *args = sys.argv[1:]
markers = {"ready-main", "other-main", "ordinary-main"}


def inside(value):
    path = Path(value).resolve() if value else None
    return path if path and path.is_relative_to(root) else None


def relative(value):
    path = inside(value)
    return str(path.relative_to(root)) if path is not None else None


def read(value):
    path = inside(value)
    return path.read_text() if path is not None and path.is_file() else ""


def marker(text):
    if not text:
        return None
    try:
        value = json.loads(text).get("fixture_marker")
    except (ValueError, AttributeError):
        return None
    return value if isinstance(value, str) and value in markers else None


env = os.environ
data = inside(env.get("XDG_DATA_HOME"))
config_dir = inside(env.get("OPENCODE_CONFIG_DIR"))
xdg_config = inside(env.get("XDG_CONFIG_HOME"))
config = []
if config_dir is not None:
    config.append(read(config_dir / "opencode.json"))
if xdg_config is not None:
    config.append(read(xdg_config / "opencode/opencode.json"))
if env.get("OPENCODE_CONFIG"):
    config.append(read(env["OPENCODE_CONFIG"]))
config.append(env.get("OPENCODE_CONFIG_CONTENT", ""))
login = marker(read(data / "opencode/auth.json")) if data else None
row = {
    "op": "version" if args == ["--version"] else "serve",
    "pid": os.getpid(),
    "paths": {name: relative(env.get(name)) for name in (
        "HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
        "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "TMPDIR", "OPENCODE_CONFIG_DIR",
        "OPENCODE_CONFIG",
    )},
    "login": login,
    "config_markers": [value for text in config if (value := marker(text))],
    "managed_projection": any("{file:" in text and "opencode-go" in text for text in config),
    "api_key_present": "OPENCODE_GO_API_KEY" in env,
    "inherited": "CANTERLOT_TEST_INHERITED" in env,
}
with (root / "receivers.jsonl").open("a") as out:
    out.write(json.dumps(row) + "\n")
os.execv(replay, [replay, *args])
