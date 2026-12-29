"""Полный и быстрый веб-шаг без сети, сборки и настоящего браузера."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


class ScrollGate(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in ("lease.sh", "check-web.sh"):
            shutil.copy(Path("scripts") / name, scripts)
        (scripts / "gate").mkdir()
        for name in ("scroll.py", "scroll-cases.txt"):
            shutil.copy(Path("scripts/gate") / name, scripts / "gate")
        web = self.root / "web"
        bin_dir = web / "node_modules/.bin"
        bin_dir.mkdir(parents=True)
        (web / "package-lock.json").write_text("{}")
        (web / "node_modules/.package-lock.json").touch()
        for name in ("node", "npx", "npm"):
            path = bin_dir / name
            path.write_text("""#!/bin/bash
set -eu
echo "${0##*/} $*" >>calls
if [[ $* == 'run build' ]]; then
    [[ $VITE_UI_TESTS == 1 && $PWA_BUILD_DIR == build && $PWA_VERSION != inherited ]]
    mkdir -p build/_app/immutable/nodes
    echo __canterlotPatchChunk >build/_app/immutable/nodes/ui.js
    if [[ $CASE == production ]]; then : >build/_app/immutable/nodes/ui.js; fi
    if [[ $CASE == stale ]]; then PWA_VERSION=old; fi
    printf '{"version":"%s"}' "$PWA_VERSION" >build/_app/version.json
fi
""")
            path.chmod(0o755)
        self.browser = bin_dir / "playwright"
        self.browser.write_text("""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
case = os.environ["CASE"]
with open("calls", "a") as calls:
    print("playwright", *sys.argv[1:], file=calls)
assert Path(os.environ["WEB_BUILD"]).resolve() == Path("build").resolve()
assert os.environ["FAKE_HUB_ONLY"] == "1"
if case == "assertion":
    sys.exit(1)
ids = Path("../scripts/gate/scroll-cases.txt").read_text().split()
def spec(tag):
    return dict(file="ui/scroll-live-tail.spec.ts", tags=[tag], ok=True,
                tests=[dict(projectName="phone", expectedStatus="passed", status="expected",
                            results=[dict(status="passed", retry=0, errors=[])])])
specs = [spec(tag) for tag in ids]
test = specs[0]["tests"][0]
if case == "skip": test["results"][0]["status"] = "skipped"
if case == "unexpected": test["expectedStatus"] = "failed"
if case == "retry": test["results"] *= 2
if case == "wrong-spec": specs[0]["file"] = "ui/other.spec.ts"
if case == "desktop": test["projectName"] = "desktop"
if case == "duplicate": specs[-1] = specs[0]
if case == "missing": specs.pop()
if case == "empty": specs.clear()
if case != "no-report":
    Path(os.environ["PLAYWRIGHT_JSON_OUTPUT_FILE"]).write_text(json.dumps(dict(
        suites=[dict(specs=specs)], errors=[],
        stats=dict(expected=len(specs), skipped=0, unexpected=0, flaky=0))))
""")
        self.browser.chmod(0o755)

    def check(self, case, *args):
        env = dict(os.environ, CASE=case, CANTERLOT_LEASE_HELD="fixture",
                   PWA_BUILD_DIR="wrong", WEB_BUILD="wrong", PWA_VERSION="inherited",
                   PATH=f"{self.browser.parent}:{os.environ['PATH']}")
        result = subprocess.run(["bash", "scripts/check-web.sh", *args], cwd=self.root,
                                env=env, text=True, capture_output=True)
        return result.returncode, result.stdout + result.stderr

    def test_fast(self):
        self.browser.unlink()
        code, output = self.check("fast", "--fast")
        self.assertEqual(code, 0, output)
        self.assertNotIn("run build", (self.root / "web/calls").read_text())

    def test_full(self):
        code, output = self.check("pass")
        self.assertEqual(code, 0, output)
        calls = (self.root / "web/calls").read_text()
        self.assertNotIn("npm ci", calls)
        self.assertEqual(calls.count("playwright "), 1, calls)
        self.assertIn("playwright test", calls)
        self.assertIn("scroll-live-tail", calls)
        self.assertIn("--project=phone", calls)
        self.assertIn("--workers=1", calls)
        tags = (self.root / "scripts/gate/scroll-cases.txt").read_text().splitlines()
        self.assertIn("scroll_passed=" + ",".join(tags), output.splitlines())

    def test_refusals(self):
        for case in ("stale", "production", "assertion", "empty", "no-report", "skip",
                     "unexpected", "retry", "desktop", "wrong-spec", "duplicate", "missing", "no-browser"):
            with self.subTest(case=case):
                if case == "no-browser":
                    self.browser.unlink()
                code, output = self.check(case)
                self.assertNotEqual(code, 0, output)
                self.assertNotIn("scroll_passed=", output)


if __name__ == "__main__":
    unittest.main()
