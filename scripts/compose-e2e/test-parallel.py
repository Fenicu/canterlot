#!/usr/bin/env python3
"""Проверка параллельного режима сквозного стенда без docker и без сетевых служб.

Здесь только чистые решения: разбиение случаев на группы, склейка отчёта в порядке
`--list`, разбор `--jobs` и владение ресурсами. Docker подменяется функцией или
подставным исполняемым файлом в PATH, поэтому тест не трогает настоящий демон и не
удаляет ничего вне своего временного каталога.
"""

import argparse
import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import checks  # noqa: E402
import ownership  # noqa: E402


def completed(args, code=0, out="", err=""):
    return subprocess.CompletedProcess(args, code, out, err)


def labels_of(entry):
    return ",".join(f"{key}={value}" for key, value in entry.items())


def fake_docker(state):
    """Подставной docker: state — ресурсы, которые «есть» в демоне."""

    def run(args):
        args = [str(arg) for arg in args]
        assert args[0] == "docker", args
        command = args[1:]
        if command[:2] == ["ps", "-a"] and "--format" in command:
            rows = []
            for row in state["containers"]:
                rows.append(json.dumps({
                    "ID": row["id"], "Names": row["name"], "State": "exited",
                    "Labels": labels_of(row.get("labels", {})),
                }))
            return completed(args, out="\n".join(rows) + ("\n" if rows else ""))
        if command[:2] == ["volume", "ls"]:
            name = None
            for index, value in enumerate(command):
                if value == "--filter" and command[index + 1].startswith("label="):
                    key, wanted = command[index + 1][len("label="):].split("=", 1)
                    name = sorted(k for k, v in state["volumes"].items() if v.get(key) == wanted)
            if name is None:
                name = sorted(state["volumes"])
            return completed(args, out="".join(item + "\n" for item in name))
        if command[:2] == ["network", "ls"]:
            name = None
            for index, value in enumerate(command):
                if value == "--filter" and command[index + 1].startswith("label="):
                    key, wanted = command[index + 1][len("label="):].split("=", 1)
                    name = sorted(k for k, v in state["networks"].items() if v.get(key) == wanted)
            if name is None:
                name = sorted(state["networks"])
            return completed(args, out="".join(item + "\n" for item in name))
        if command[:2] == ["volume", "inspect"]:
            name = command[-1]
            return completed(args, 0 if name in state["volumes"] else 1,
                             name + "\n" if name in state["volumes"] else "no such volume\n")
        if command[:2] == ["image", "inspect"]:
            return completed(args, 0 if command[2] in state["tags"] else 1,
                             "" if command[2] in state["tags"] else "no such image\n")
        if command[:2] == ["rm", "-f"]:
            wanted = set(command[2:])
            before = len(state["containers"])
            state["containers"] = [row for row in state["containers"] if row["id"] not in wanted]
            return completed(args, 0 if len(state["containers"]) != before else 1)
        if command[:1] == ["volume"] and command[1] == "rm":
            wanted = set(command[2:])
            missing = wanted - set(state["volumes"])
            for name in wanted:
                state["volumes"].pop(name, None)
            return completed(args, 1 if missing else 0, err="no such volume\n" if missing else "")
        if command[:1] == ["network"] and command[1] == "rm":
            wanted = set(command[2:])
            missing = wanted - set(state["networks"])
            for name in wanted:
                state["networks"].pop(name, None)
            return completed(args, 1 if missing else 0, err="no such network\n" if missing else "")
        if command[:1] == ["rmi"]:
            wanted = set(command[1:])
            missing = wanted - state["tags"]
            state["tags"] -= wanted
            return completed(args, 1 if missing else 0, err="no such image\n" if missing else "")
        raise AssertionError(f"unexpected docker command: {args}")

    return run


class Grouping(unittest.TestCase):
    def test_groups_keep_the_list_order_and_one_stack_per_group(self):
        selected = list(checks.CASES)
        groups = checks.group_cases(selected)
        self.assertEqual([group["group"] for group in groups][0], "main")
        self.assertEqual(len(groups[0]["cases"]), 14, "the 14 main cases must stay one group")
        flat = [name for group in groups for name in group["cases"]]
        self.assertEqual(flat, selected, "grouping must not reorder or duplicate cases")
        for group in groups:
            self.assertEqual(group["group"], checks.CASES[group["cases"][0]][1])

    def test_filtered_cases_stay_in_list_order_inside_their_groups(self):
        selected = ["signin_link", "fresh_bootstrap", "offline_first_start", "updater_cross_version"]
        selected = [name for name in checks.CASES if name in selected]
        groups = checks.group_cases(selected)
        self.assertEqual([group["group"] for group in groups], ["main", "offline", "updater-cross"])
        self.assertEqual(groups[0]["cases"], ["fresh_bootstrap", "signin_link"])


class Aggregation(unittest.TestCase):
    def test_entries_are_returned_in_list_order_and_missing_cases_fail_closed(self):
        selected = list(checks.CASES)
        groups = checks.group_cases(selected)
        results = {}
        for group in groups:
            results[group["group"]] = {
                "complete": True,
                "cases": [
                    {"name": name, "status": "passed", "duration_seconds": 1.0}
                    for name in group["cases"]
                ],
            }
        entries = checks.aggregate_cases(selected, groups, results, {})
        self.assertEqual([entry["name"] for entry in entries], selected)
        self.assertTrue(all(entry["status"] == "passed" for entry in entries))

        results["main"] = {"complete": False, "cases": [{"name": "fresh_bootstrap", "status": "passed",
                                                         "duration_seconds": 1.0}], "error": "killed"}
        entries = checks.aggregate_cases(selected, groups, results, {"main": "worker was killed"})
        self.assertEqual([entry["name"] for entry in entries], selected)
        by_name = {entry["name"]: entry for entry in entries}
        self.assertEqual(by_name["fresh_bootstrap"]["status"], "passed")
        self.assertEqual(by_name["signin_link"]["status"], "failed")
        self.assertIn("killed", by_name["signin_link"]["reason"])

    def test_duplicate_or_foreign_entries_fail_the_aggregate(self):
        selected = ["fresh_bootstrap", "signin_link"]
        groups = [{"group": "main", "cases": selected}]
        results = {"main": {"complete": True, "cases": [
            {"name": "fresh_bootstrap", "status": "passed", "duration_seconds": 1},
            {"name": "fresh_bootstrap", "status": "passed", "duration_seconds": 1},
            {"name": "not_selected", "status": "passed", "duration_seconds": 1},
        ]}}
        entries = checks.aggregate_cases(selected, groups, results, {})
        self.assertEqual([entry["name"] for entry in entries], selected)
        self.assertEqual(entries[0]["status"], "failed")
        self.assertIn("duplicate", entries[0]["reason"])
        self.assertEqual(entries[1]["status"], "failed")
        self.assertIn("did not run", entries[1]["reason"])


class Digests(unittest.TestCase):
    def test_the_digest_comes_from_the_requested_repository(self):
        ref = "127.0.0.1:41009/canterlot-hub:1.2.3"
        foreign = "ghcr.io/example/canterlot-hub@sha256:" + "1" * 64
        ours = "127.0.0.1:41009/canterlot-hub@sha256:" + "2" * 64
        self.assertEqual(checks.repository_digest(ref, [foreign, ours]), "sha256:" + "2" * 64)
        with self.assertRaises(checks.Failure):
            checks.repository_digest(ref, [foreign])
        with self.assertRaises(checks.Failure):
            checks.repository_digest(ref, [ours, ours])
        with self.assertRaises(checks.Failure):
            checks.repository_digest(ref, None)


class CommandLine(unittest.TestCase):
    def test_jobs_is_bounded_and_defaults_to_one(self):
        base = ["--images", "images.json", "--report", "report.json"]
        with mock.patch("pathlib.Path.is_file", return_value=True):
            self.assertEqual(checks.parse_args(base).jobs, 1)
            self.assertEqual(checks.parse_args(base + ["--jobs", "4"]).jobs, 4)
            for bad in ("0", "5", "-1", "many"):
                with self.subTest(jobs=bad), contextlib.redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as raised:
                        checks.parse_args(base + ["--jobs", bad])
                    self.assertEqual(raised.exception.code, 2)

    def test_list_still_prints_the_case_names(self):
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(checks.main(["--list"]), 0)
        self.assertEqual(out.getvalue().splitlines(), list(checks.CASES))


class OwnershipModel(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="aio-test-parallel.")
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()
        self.report = self.root / "report.json"
        self.report.write_text("{}")
        self.path = ownership.path_for(self.report)

    def header(self, workers=1):
        return ownership.new_header(
            report=self.report, base_nonce="0123456789abcdef", jobs=workers,
            images_sha256="a" * 64, previous_images_sha256=None,
            tmpdir=self.root,
        )

    def add_worker(self, data, index=0, group="main", work=None):
        nonce = f"{data['base_nonce']}{index:02d}"
        worker = ownership.new_worker(
            data, index=index, nonce=nonce, group=group,
            work=work or (self.root / f"aio-test-e2e.{nonce}.work"),
            ports=[41000 + index * 10 + offset for offset in range(3)],
            registry_port=41009 + index * 10,
            subnets=[f"172.30.{200 + index}.0/24"],
        )
        worker["cases"] = ["fresh_bootstrap"]
        ownership.add_worker(data, worker)
        return worker

    def test_registration_requires_an_exact_worker_scope(self):
        data = self.header()
        worker = self.add_worker(data)
        ownership.register_resource(data, 0, "registry", worker["registry"])
        ownership.register_resource(data, 0, "registry-volume", worker["registry_volume"])
        tag = f"127.0.0.1:{worker['registry_port']}/canterlot-hub:1.2.3"
        ownership.register_resource(data, 0, "tag", tag)
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 0, "registry", "somebody-else-registry")
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 1, "tag", tag)
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 0, "tag", "127.0.0.1:9/canterlot-hub:latest")

    def test_scan_finds_only_this_run_and_cleanup_removes_only_it(self):
        data = self.header()
        worker = self.add_worker(data)
        ownership.register_resource(data, 0, "registry", worker["registry"])
        ownership.register_resource(data, 0, "registry-volume", worker["registry_volume"])
        tag = f"127.0.0.1:{worker['registry_port']}/canterlot-hub:1.2.3"
        ownership.register_resource(data, 0, "tag", tag)
        project = worker["project"]
        state = {
            "containers": [
                {"id": "own1", "name": f"{project}-hub-1",
                 "labels": {"com.docker.compose.project": project}},
                {"id": "own2", "name": worker["registry"], "labels": {}},
                {"id": "own3", "name": f"{project}-peek", "labels": {}},
                {"id": "foreign", "name": "aio-test-e2e-ffffffffffff-main-hub-1",
                 "labels": {"com.docker.compose.project": "aio-test-e2e-ffffffffffff-main"}},
            ],
            "volumes": {
                f"{project}_hub-etc": {"com.docker.compose.project": project},
                worker["registry_volume"]: {},
                "someone-elses-volume": {},
            },
            "networks": {
                f"{project}_core": {"com.docker.compose.project": project},
                "bridge": {},
                "someone-elses-network": {},
            },
            "tags": {tag, "127.0.0.1:9/canterlot-hub:foreign"},
        }
        found = ownership.scan(data, run=fake_docker(state))
        self.assertEqual({item["id"] for item in found["containers"]}, {"own1", "own2", "own3"})
        self.assertEqual(found["volumes"], [f"{project}_hub-etc", worker["registry_volume"]])
        self.assertEqual(found["networks"], [f"{project}_core"])
        self.assertEqual(found["tags"], [tag])
        self.assertEqual(found["work"], [])

        result = ownership.cleanup(data, run=fake_docker(state))
        self.assertTrue(result["ok"], result)
        self.assertEqual([row["id"] for row in state["containers"]], ["foreign"])
        self.assertEqual(set(state["volumes"]), {"someone-elses-volume"})
        self.assertEqual(set(state["networks"]), {"bridge", "someone-elses-network"})
        self.assertEqual(state["tags"], {"127.0.0.1:9/canterlot-hub:foreign"})

    def test_cleanup_reports_a_leftover_instead_of_claiming_success(self):
        data = self.header()
        worker = self.add_worker(data)
        project = worker["project"]
        state = {
            "containers": [{"id": "stuck", "name": f"{project}-hub-1",
                            "labels": {"com.docker.compose.project": project}}],
            "volumes": {}, "networks": {}, "tags": set(),
        }

        def stuck(args):
            if args[1:3] == ["rm", "-f"]:
                return completed(args, 1, err="device busy\n")
            return fake_docker(state)(args)

        result = ownership.cleanup(data, run=stuck)
        self.assertFalse(result["ok"])
        self.assertTrue(result["errors"])
        self.assertIn("stuck", " ".join(result["errors"]))

    def test_tampered_header_is_refused_without_touching_anything(self):
        data = self.header()
        self.add_worker(data)
        data["workers"][0]["project"] = "some-other-project"
        state = {"containers": [], "volumes": {}, "networks": {}, "tags": set()}
        with self.assertRaises(ownership.OwnershipError):
            ownership.scan(data, run=fake_docker(state))
        self.assertEqual(state["containers"], [])

    def test_work_directory_must_be_a_plain_directory_under_tmpdir(self):
        data = self.header()
        worker = self.add_worker(data)
        outside = self.root.parent / "aio-test-e2e.outside.work"
        data["workers"][0]["work"] = str(outside)
        with self.assertRaises(ownership.OwnershipError):
            ownership.validate(data, tmpdir=self.root)
        inside = self.root / f"aio-test-e2e.{worker['nonce']}.work"
        inside.mkdir()
        (inside / ".ownership-nonce").write_text(worker["nonce"] + "\n")
        data["workers"][0]["work"] = str(inside)
        ownership.validate(data, tmpdir=self.root)
        result = ownership.cleanup(data, run=fake_docker(
            {"containers": [], "volumes": {}, "networks": {}, "tags": set()}))
        self.assertTrue(result["ok"], result)
        self.assertFalse(inside.exists())


class OwnershipFile(unittest.TestCase):
    def test_atomic_round_trip_and_status(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-parallel.") as tmp:
            path = Path(tmp) / "report.json.ownership.json"
            data = ownership.new_header(report=Path(tmp) / "report.json",
                                        base_nonce="0123456789abcdef", jobs=1,
                                        images_sha256="b" * 64, previous_images_sha256=None,
                                        tmpdir=Path(tmp).resolve())
            file = ownership.Ownership(path)
            file.create(data)
            self.assertEqual(file.read()["status"], "running")
            file.set_status("cleaned", cleanup={"ok": True})
            self.assertEqual(file.read()["status"], "cleaned")
            self.assertEqual(path.stat().st_mode & 0o777, 0o644)


class Ports(unittest.TestCase):
    def test_allocated_ports_are_unique_and_avoid_excluded_ones(self):
        with mock.patch.object(ownership, "free_port", side_effect=[100, 101, 100, 102, 103]):
            ports = ownership.allocate_ports(3, exclude={101})
        self.assertEqual(ports, [100, 102, 103])


class ParallelRun(unittest.TestCase):
    """Оркестрация без docker: подменены подготовка, процесс группы и уборка."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="aio-test-parallel.")
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.images = self.root / "images.json"
        self.images.write_text(json.dumps({"hub": {"id": "sha256:" + "0" * 64}}))

    def invoke(self, selected, run_group, jobs=2, cleanup=None, allow_skip=(), subnets=None):
        report_path = self.root / "report.json"
        report = {"started_at": "2026-01-01T00:00:00Z", "images": {}, "previous_images": None,
                  "selected": selected, "allowed_skips": list(allow_skip), "ok": False, "cases": []}

        def write_report():
            report_path.write_text(json.dumps(report))

        args = argparse.Namespace(jobs=jobs, allow_skip=list(allow_skip))
        shared = {"npm_public": str(self.root / "npm"), "previous_locks": None,
                  "speech_ref": None, "speech_reason": "no speech"}
        pool = subnets or [f"172.30.{200 + index}" for index in range(24)]
        with mock.patch.object(checks, "shared_prepare", return_value=shared), \
                mock.patch.object(checks.d, "free_subnets", return_value=pool), \
                mock.patch.object(checks, "run_group", side_effect=run_group), \
                mock.patch.object(checks.own, "cleanup",
                                  return_value=cleanup or {"ok": True, "errors": [], "removed": {},
                                                          "remaining": {}}):
            code = checks.run_parallel(args, self.images, None, selected, report_path, report,
                                       self.root / "logs", 0.0, write_report)
        return code, report, report_path

    def test_cases_are_merged_in_list_order_and_the_ownership_file_is_finished(self):
        selected = [name for name in checks.CASES
                    if name in ("fresh_bootstrap", "signin_link", "offline_first_start",
                                "updater_cross_version")]

        def group(spec):
            checks.own.atomic_write_json(Path(spec["result"]), {
                "complete": True,
                "cases": [{"name": name, "status": "passed", "duration_seconds": 0.1}
                          for name in spec["cases"]],
            })

        code, report, report_path = self.invoke(selected, group)
        self.assertEqual(code, 0, report)
        self.assertEqual([entry["name"] for entry in report["cases"]], selected)
        self.assertEqual(report["selected"], selected)
        ownership_path = Path(str(report_path) + ".ownership.json")
        self.assertTrue(ownership_path.is_file())
        data = json.loads(ownership_path.read_text())
        self.assertEqual(data["status"], "cleaned")
        self.assertEqual(len(data["workers"]), 3)
        self.assertEqual(report["jobs"], 2)
        self.assertTrue(report["cleanup"]["ok"])
        self.assertTrue(report["ok"])

    def test_preallocated_subnets_are_passed_to_compose_as_a_third_octet(self):
        nonce = "0123456789abcdef00"
        work = self.root / f"aio-test-e2e.{nonce}.work"
        ctx = checks.Context("unused", None, nonce=nonce, work=work,
                             ports=[41200, 41201, 41202], registry_port=41209,
                             subnets=["172.30.200.0/24", "172.30.201.0/24"],
                             declared_stacks=["main"])
        try:
            self.assertEqual(ctx.allocate_subnets(2), ["172.30.200", "172.30.201"])
        finally:
            ctx.close()
        self.assertFalse(work.exists())

    def test_subnets_are_recycled_between_finished_groups(self):
        selected = list(checks.CASES)
        pool = [f"172.30.{200 + index}" for index in range(6)]

        def group(spec):
            checks.own.atomic_write_json(Path(spec["result"]), {
                "complete": True,
                "cases": [{"name": name, "status": "passed", "duration_seconds": 0.0}
                          for name in spec["cases"]],
            })

        code, report, _ = self.invoke(selected, group, jobs=2, subnets=pool)
        self.assertEqual(code, 0, report.get("errors", report))
        self.assertEqual([entry["name"] for entry in report["cases"]], selected)

    def test_a_shared_context_only_reads_the_parent_projection(self):
        nonce = "0123456789abcdef00"
        work = self.root / f"aio-test-e2e.{nonce}.work"
        public = self.root / "shared-public"
        public.mkdir()
        ctx = checks.Context("unused", None, nonce=nonce, work=work,
                             ports=[41210, 41211, 41212], registry_port=41219,
                             subnets=["172.30.202.0/24", "172.30.203.0/24"],
                             declared_stacks=["main"],
                             shared={"npm_public": str(public), "previous_locks": None,
                                     "speech_ref": None, "speech_reason": "not installed"})
        try:
            ctx.prepare()
            self.assertEqual(ctx.npm_registry, public)
            self.assertEqual(ctx.speech_reason, "not installed")
        finally:
            ctx.close()
        self.assertFalse(work.exists())

    def test_a_dead_worker_fails_its_unreported_cases(self):
        selected = ["fresh_bootstrap", "signin_link"]

        def group(spec):
            checks.own.atomic_write_json(Path(spec["result"]), {
                "complete": False,
                "error": "killed",
                "cases": [{"name": "fresh_bootstrap", "status": "passed", "duration_seconds": 0.1}],
            })
            os._exit(7)

        code, report, _ = self.invoke(selected, group, jobs=1)
        self.assertEqual(code, 1, report)
        by_name = {entry["name"]: entry for entry in report["cases"]}
        self.assertEqual([entry["name"] for entry in report["cases"]], selected)
        self.assertEqual(by_name["fresh_bootstrap"]["status"], "passed")
        self.assertEqual(by_name["signin_link"]["status"], "failed")
        self.assertIn("worker exited", by_name["signin_link"]["reason"])
        self.assertFalse(report["ok"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
