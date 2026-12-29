"""Проверки на искусственных lock-файлах, без запросов к OSV."""

import contextlib
import datetime
import io
import json
from pathlib import Path
import runpy
import tempfile
import unittest


class Advisories(unittest.TestCase):
    def setUp(self):
        self.audit = runpy.run_path(str(Path(__file__).with_name("advisories.py")))["main"]
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "web").mkdir()
        (self.root / "scripts/gate").mkdir(parents=True)
        (self.root / "Cargo.lock").write_text("""
version = 4
[[package]]
name = "private-workspace"
version = "1.0.0"
[[package]]
name = "example"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
""")
        (self.root / "web/package-lock.json").write_text(json.dumps({
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "local-app"},
                "node_modules/outer/node_modules/@scope/dev": {
                    "version": "2.3.4", "dev": True,
                    "resolved": "https://registry.npmjs.org/@scope/dev/-/dev-2.3.4.tgz",
                },
            },
        }))
        self.rule = dict(ecosystem="crates.io", name="example", version="1.2.3",
                         id="RUSTSEC-2026-0001", accepted="2026-01-01",
                         review="2026-01-31", reason="Только для сборки документации.")
        self.hits = {"example": ["RUSTSEC-2026-0001"]}
        self.sent = set()

    def reply(self, queries):
        results = []
        for query in queries:
            package = query["package"]
            name = package["name"]
            self.sent.add((package["ecosystem"], name, query["version"]))
            hits = self.hits.get(name, [])
            results.append({"vulns": [{"id": hit, "modified": "2026-01-01T00:00:00Z"}
                                      for hit in hits]} if hits else {})
        return {"results": results}

    def check(self, code, rules=(), query=None):
        (self.root / "scripts/gate/exceptions.json").write_text(json.dumps(rules))
        log = io.StringIO()
        with contextlib.redirect_stderr(log), contextlib.redirect_stdout(log):
            rc = self.audit(self.root, datetime.date(2026, 1, 15), query or self.reply)
        self.assertEqual(rc, code, log.getvalue())
        return log.getvalue()

    def test_public_locks_including_nested_dev_only(self):
        self.hits.clear()
        self.check(0)
        self.assertEqual(self.sent, {("crates.io", "example", "1.2.3"),
                                    ("npm", "@scope/dev", "2.3.4")})

    def test_exact_exception_never_hides_another_finding(self):
        self.assertIn("RUSTSEC-2026-0001", self.check(1))
        self.check(0, [self.rule])
        self.hits["@scope/dev"] = ["GHSA-2222-3333-4444"]
        self.assertIn("GHSA-2222-3333-4444", self.check(1, [self.rule]))

    def test_invalid_or_stale_exception(self):
        self.check(2, [{**self.rule, "review": "2026-02-01"}])
        self.check(2, [self.rule, self.rule])
        self.check(2, [{**self.rule, "reason": " "}])
        self.hits.clear()
        self.assertIn("stale", self.check(1, [self.rule]))

    def test_mismatch(self):
        for key, changed in dict(ecosystem="npm", name="other", version="1.2.4",
                                 id="RUSTSEC-2026-0002").items():
            with self.subTest(key=key):
                self.assertIn("RUSTSEC-2026-0001", self.check(1, [{**self.rule, key: changed}]))

    def test_review_due_today_or_expired(self):
        for day in ("2026-01-14", "2026-01-15"):
            self.assertIn(day, self.check(1, [{**self.rule, "review": day}]))

    def test_unavailable_or_incomplete_data(self):
        def offline(_):
            raise OSError("offline")

        self.assertIn("offline", self.check(2, query=offline))
        for bad in ({}, {"results": []}, {"results": [{}, None]},
                    {"results": [{"vulns": [{}]}, {}]},
                    {"results": [{}, {"next_page_token": "more"}]},
                    {"results": [{"error": "failed"}, {}]}):
            with self.subTest(bad=bad):
                self.assertIn("OSV", self.check(2, query=lambda _: bad))

    def test_no_partial_inventory(self):
        for lock in ("Cargo.lock", "web/package-lock.json"):
            path = self.root / lock
            original = path.read_text()
            path.write_text("{}")
            self.check(2)
            self.assertFalse(self.sent)
            path.write_text(original)


if __name__ == "__main__":
    unittest.main(verbosity=2)
