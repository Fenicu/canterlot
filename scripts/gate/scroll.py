"""Запуск из web/ на сборке текущего прохода. Гейт сверяет итог с перечнем в репозитории."""
import json
import os
from pathlib import Path
import subprocess
import sys


def require(condition, message):
    if not condition:
        raise SystemExit(f"scroll: {message}")


def verify(report):
    expected = Path(__file__).with_name("scroll-cases.txt").read_text().splitlines()
    require(expected and sorted(set(expected)) == expected, "invalid case list")
    stats = report["stats"]
    require(not report["errors"] and stats["expected"] == len(expected)
            and all(stats[key] == 0 for key in ("skipped", "unexpected", "flaky")),
            f"unexpected results: {stats}")
    suite, = report["suites"]
    require(not suite.get("suites"), "unexpected nested suites")
    passed = []
    for spec in suite["specs"]:
        tag, = spec["tags"]
        test, = spec["tests"]
        result, = test["results"]
        require(spec["file"] == "ui/scroll-live-tail.spec.ts" and spec["ok"]
                and test["projectName"] == "phone" and test["expectedStatus"] == "passed"
                and test["status"] == "expected" and result["status"] == "passed"
                and result["retry"] == 0 and not result["errors"], f"invalid result for {tag}")
        passed.append(tag)
    require(sorted(passed) == expected, f"expected {expected}, got {passed}")
    print("scroll_passed=" + ",".join(expected))


def main():
    version, logs = sys.argv[1:]
    app = Path("build/_app")
    require(json.loads((app / "version.json").read_text())["version"] == version, "stale build")
    # Страница /__test/primitives экспортирует этот метод только при VITE_UI_TESTS=1.
    require(any("__canterlotPatchChunk" in node.read_text()
                for node in (app / "immutable/nodes").glob("*.js")), "missing UI test build")
    report = Path(logs).resolve() / "scroll.json"
    env = dict(os.environ, WEB_BUILD=str(Path("build").resolve()), EDGE_HOST="127.0.0.1",
               FAKE_HUB_ONLY="1", CONTROL_PORT="0", PW_SCREENSHOTS="0",
               NO_PROXY="127.0.0.1", no_proxy="127.0.0.1",
               PLAYWRIGHT_JSON_OUTPUT_FILE=str(report))
    for key in ("HUB_URL", "PROXY_SECRET", "PROXY_SECRET_FILE"):
        env.pop(key, None)
    subprocess.run(["node_modules/.bin/playwright", "test", r"/ui/scroll-live-tail\.spec\.ts$",
                    "--project=phone", "--workers=1", "--retries=0", "--forbid-only",
                    "--trace=off", "--reporter=list,json"], env=env, check=True)
    verify(json.loads(report.read_text()))


if __name__ == "__main__":
    main()
