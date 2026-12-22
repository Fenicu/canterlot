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


def fake_docker(state):
    """Подставной docker: state — ресурсы, которые «есть» в демоне."""

    def run(args):
        args = [str(arg) for arg in args]
        assert args[0] == "docker", args
        command = args[1:]
        if command[:2] == ["ps", "-a"] and "--format" in command:
            return completed(args, out="".join(
                f"{row['id']}|{row['name']}\n" for row in state["containers"]))
        if command[:2] == ["ps", "-aq"]:
            filters = [command[index + 1] for index, value in enumerate(command)
                       if value == "--filter"]
            wanted = set()
            for item in filters:
                key, wanted_value = item.split("=", 1)
                if key != "label" or "=" not in wanted_value:
                    raise AssertionError(item)
                label, value = wanted_value.split("=", 1)
                wanted.update(row["id"] for row in state["containers"]
                              if row.get("labels", {}).get(label) == value)
            return completed(args, out="".join(item + "\n" for item in sorted(wanted)))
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
            ref = command[-1]
            if ref not in state["tags"]:
                return completed(args, 1, err="no such image\n")
            return completed(args, out=state["tags"][ref] + "\n")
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
            missing = wanted - set(state["tags"])
            for name in wanted:
                state["tags"].pop(name, None)
            return completed(args, 1 if missing else 0, err="no such image\n" if missing else "")
        raise AssertionError(f"unexpected docker command: {args}")

    return run


class FakeApi:
    """Ответы API, нужные первому старту, без сети и Caddy."""

    def __init__(self, port):
        self.port = port

    def raw(self, method, path, body=None, headers=None, timeout=60):
        if method == "GET" and path == "/":
            return 200, "", {
                "content-type": "text/html; charset=utf-8",
                "content-security-policy": f"ws://localhost:{self.port}",
            }
        raise AssertionError(f"unexpected API request: {method} {path}")

    def call(self, method, path, body=None):
        if method == "GET" and path == "/api/v1/config":
            return {"deployment": "compose", "version": "1.79.0"}
        raise AssertionError(f"unexpected API call: {method} {path}")

    def sign_in(self, link):
        return 200


class FakeStack:
    """Снимок карточки машины: available до первого отчёта, без docker и сети."""

    def __init__(self, *, offline=False):
        self.offline = offline
        self.dictation = False
        self.port = 8080
        self.extra_env = {}
        self.api = FakeApi(self.port)
        self.init_link = None
        self.initial_versions = None
        self.wait_worker_calls = []
        self.configure_calls = 0
        self.up_calls = []
        self.after_configure = None
        self.machine_snapshot = {
            "id": "00000000-0000-0000-0000-000000000001",
            "name": "compose",
            "availability": "unavailable",
            "worker_version": None,
            "harnesses": [],
            "missing_harnesses": [],
        }

    def publish(self, *, worker_version, harnesses, missing_harnesses):
        self.machine_snapshot.update({
            "worker_version": worker_version,
            "harnesses": harnesses,
            "missing_harnesses": missing_harnesses,
        })

    def machine(self):
        return self.machine_snapshot

    def installed_versions(self):
        return {h["id"]: h.get("installed_version") for h in self.machine()["harnesses"]}

    def up(self, *services, timeout=None):
        self.up_calls.append((services, timeout))
        if services == ("worker",):
            # Сеть вернулась: пересоздание воркера поднимает CLI и обновляет отчёт.
            self.publish(worker_version="1.79.0",
                         harnesses=harness_rows(checks.PINS),
                         missing_harnesses=[])
            self.machine_snapshot["availability"] = "available"

    def wait_hub(self):
        pass

    def wait_worker(self, timeout=900):
        self.wait_worker_calls.append(timeout)
        self.machine_snapshot["availability"] = "available"

    def read_init_link(self):
        self.init_link = "http://example.invalid/#token"
        return [self.init_link]

    def configure_clis(self):
        self.configure_calls += 1
        if self.after_configure is not None:
            self.after_configure()

    def sign_in(self):
        pass

    def write_env(self):
        pass

    def logs(self, service):
        if service == "init":
            return "state=Fresh\n"
        if service == "worker":
            lines = [f"{name} is not installed; restart the worker to retry"
                     for name in checks.d.HARNESS_OF]
            lines += ["install failed"] * len(checks.d.HARNESS_OF)
            return "\n".join(lines) + "\n"
        return ""

    def inspect(self, service, template):
        if service == "worker":
            return "0 running"
        raise AssertionError(service)

    def containers(self):
        return {name: {"State": "exited", "ExitCode": 0}
                for name in ("secrets", "init", "worker-init")}

    def sql(self, query):
        if "select count(*) from installation" in query:
            return [["1", "1", "1", "1"]]
        raise AssertionError(query)

    def scalar(self, query):
        if "from _sqlx_migrations" in query:
            return str(checks.SCHEMA)
        raise AssertionError(query)


class FakeContext:
    def __init__(self, stack):
        self.fake_stack = stack
        self.stacks = {}

    def new_stack(self, name, **kwargs):
        self.stacks[name] = self.fake_stack
        return self.fake_stack

    def stack(self, name, factory):
        if name not in self.stacks:
            factory()
        return self.stacks[name]


def harness_rows(versions):
    return [{"id": harness, "installed_version": version}
            for harness, version in versions.items()]


def missing_rows(harnesses, error="install failed"):
    return [{"id": harness, "error": error} for harness in harnesses]


def controlled_wait(on_pending=None):
    """Заменяет ожидание на ограниченный перебор проб без времени и повторов."""
    calls = []

    def wait(what, probe, timeout, interval=1.0):
        record = {"what": what, "timeout": timeout, "interval": interval, "values": []}
        calls.append(record)
        for _ in range(4):
            value = probe()
            record["values"].append(value)
            if value:
                return value
            if on_pending is not None:
                on_pending()
        raise checks.Failure(f"controlled timeout waiting for {what}")

    return wait, calls


class FirstStartReport(unittest.TestCase):
    """Первый старт читает снимок только после зафиксированного отчёта машины."""

    def test_online_first_start_waits_for_the_first_report(self):
        stack = FakeStack()
        ctx = FakeContext(stack)

        def publish():
            stack.publish(worker_version="1.79.0",
                          harnesses=harness_rows(checks.PINS), missing_harnesses=[])

        wait, calls = controlled_wait(publish)
        with mock.patch.object(checks, "wait_for", new=wait):
            result = checks.fresh_bootstrap(ctx)
        self.assertEqual(result["clis"], checks.PINS)
        self.assertEqual(stack.initial_versions, checks.PINS)
        self.assertEqual(stack.configure_calls, 1)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0]["values"], [None, "1.79.0"])
        self.assertGreater(calls[0]["timeout"], 0)
        self.assertGreater(calls[0]["interval"], 0)

    def test_offline_first_start_waits_for_the_first_report(self):
        stack = FakeStack(offline=True)
        ctx = FakeContext(stack)

        def publish():
            stack.publish(worker_version="1.79.0", harnesses=[],
                          missing_harnesses=missing_rows(checks.PINS))

        wait, calls = controlled_wait(publish)
        with mock.patch.object(checks, "wait_for", new=wait), \
                mock.patch.object(checks.time, "sleep", return_value=None):
            checks.offline_first_start(ctx)
        self.assertEqual(stack.wait_worker_calls, [900])
        self.assertEqual(len(calls), 3)
        report_wait = [call for call in calls if call["values"] and call["values"][0] is None]
        self.assertEqual(len(report_wait), 1)
        self.assertEqual(report_wait[0]["values"], [None, "1.79.0"])
        self.assertGreater(report_wait[0]["timeout"], 0)
        self.assertGreater(report_wait[0]["interval"], 0)
        self.assertEqual([call["values"] for call in calls if call is not report_wait[0]],
                         [[True], [True]])
        self.assertEqual(stack.up_calls[-1], (("worker",), 600))
        self.assertEqual(stack.installed_versions(), checks.PINS)

    def test_online_observes_bad_initial_report_and_keeps_it(self):
        bad_reports = {
            "incorrect": harness_rows({h: "0.0.0" for h in checks.PINS}),
            "absent": [],
            "incomplete": harness_rows({h: v for h, v in checks.PINS.items() if h != "pi"}),
        }
        for label, rows in bad_reports.items():
            with self.subTest(label):
                stack = FakeStack()
                stack.after_configure = lambda s=stack: s.publish(
                    worker_version="1.79.0",
                    harnesses=harness_rows(checks.PINS), missing_harnesses=[])
                ctx = FakeContext(stack)

                def publish(r=rows, s=stack):
                    s.publish(worker_version="1.79.0", harnesses=r, missing_harnesses=[])

                wait, calls = controlled_wait(publish)
                with mock.patch.object(checks, "wait_for", new=wait):
                    with self.assertRaises(checks.Failure) as raised:
                        checks.fresh_bootstrap(ctx)
                self.assertIn("installed CLIs", str(raised.exception))
                self.assertNotEqual(stack.initial_versions, checks.PINS)
                self.assertEqual(stack.configure_calls, 1)
                self.assertEqual(len(calls), 1)
                self.assertEqual(calls[0]["values"], [None, "1.79.0"])

    def test_offline_observes_bad_initial_report_and_keeps_it(self):
        bad_reports = {
            "absent": [],
            "incomplete": missing_rows([h for h in checks.PINS if h != "pi"]),
            "incorrect": missing_rows(list(checks.d.HARNESS_OF)),
        }
        for label, missing in bad_reports.items():
            with self.subTest(label):
                stack = FakeStack(offline=True)
                ctx = FakeContext(stack)

                def publish(rows=missing, s=stack):
                    s.publish(worker_version="1.79.0", harnesses=[], missing_harnesses=rows)

                wait, calls = controlled_wait(publish)
                with mock.patch.object(checks, "wait_for", new=wait), \
                        mock.patch.object(checks.time, "sleep", return_value=None):
                    with self.assertRaises(checks.Failure) as raised:
                        checks.offline_first_start(ctx)
                self.assertIn("offline listed", str(raised.exception))
                report_wait = [call for call in calls if call["values"] and call["values"][0] is None]
                self.assertEqual(len(report_wait), 1)
                self.assertEqual(report_wait[0]["values"], [None, "1.79.0"])
                self.assertEqual(len(calls), 3)
                self.assertEqual(stack.installed_versions(), checks.PINS)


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

    def test_cleanup_proof_is_opt_in_for_a_single_job(self):
        base = ["--images", "images.json", "--report", "report.json"]
        with mock.patch("pathlib.Path.is_file", return_value=True):
            self.assertFalse(checks.parse_args(base).require_cleanup)
            self.assertTrue(checks.parse_args(base + ["--require-cleanup"]).require_cleanup)

    def test_require_cleanup_routes_a_single_job_through_the_grouped_ledger(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-parallel.") as tmp:
            images = Path(tmp) / "images.json"
            images.write_text("{}")
            args = ["--images", str(images), "--report", str(Path(tmp) / "report.json"),
                    "--jobs", "1", "--require-cleanup"]
            with mock.patch.object(checks.shutil, "which", return_value="/bin/true"), \
                    mock.patch.object(checks, "run_parallel", return_value=0) as parallel:
                self.assertEqual(checks.main(args), 0)
            parallel.assert_called_once()
            self.assertEqual(parallel.call_args.args[0].jobs, 1)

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

    def tag(self, worker, version="1.2.3"):
        return (f"127.0.0.1:{worker['registry_port']}/canterlot-hub:"
                f"{version}-{worker['nonce']}")

    def image(self, letter="a"):
        return "sha256:" + letter * 64

    def test_registration_requires_an_exact_worker_scope_and_image_id(self):
        data = self.header()
        worker = self.add_worker(data)
        ownership.register_resource(data, 0, "registry", worker["registry"])
        ownership.register_resource(data, 0, "registry-volume", worker["registry_volume"])
        tag = self.tag(worker)
        ownership.register_resource(data, 0, "tag", tag, image_id=self.image())
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 0, "registry", "somebody-else-registry")
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 1, "tag", tag, image_id=self.image())
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 0, "tag", "127.0.0.1:9/canterlot-hub:latest",
                                        image_id=self.image())
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 0, "tag", tag, image_id="sha256:short")
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(data, 0, "tag", tag, image_id=self.image("b"))
        with self.assertRaises(ownership.OwnershipError):
            ownership.register_resource(
                data, 0, "tag",
                f"127.0.0.1:{worker['registry_port']}/canterlot-hub:1.2.3",
                image_id=self.image())

    def test_zero_workers_find_the_parent_helper_and_nothing_else(self):
        data = self.header()
        parent = data["parent"]["lock_container"]
        state = {
            "containers": [
                {"id": "parent", "name": parent, "labels": {}},
                {"id": "lookalike", "name": parent + "-extra", "labels": {}},
                {"id": "foreign", "name": "unrelated", "labels": {}},
            ],
            "volumes": {}, "networks": {}, "tags": {},
        }
        found = ownership.scan(data, run=fake_docker(state))
        self.assertEqual([item["id"] for item in found["containers"]], ["parent"])
        self.assertEqual(found["tags"], [])

    def test_scan_finds_two_workers_their_one_offs_and_labels_but_not_lookalikes(self):
        data = self.header()
        first = self.add_worker(data, index=0, group="main")
        second = self.add_worker(data, index=1, group="offline")
        for worker in (first, second):
            ownership.register_resource(data, worker["index"], "registry", worker["registry"])
            ownership.register_resource(data, worker["index"], "registry-volume",
                                        worker["registry_volume"])
        tag = self.tag(first)
        ownership.register_resource(data, 0, "tag", tag, image_id=self.image())
        first_project, second_project = first["project"], second["project"]
        state = {
            "containers": [
                {"id": "first-compose", "name": f"{first_project}-hub-1",
                 "labels": {"com.docker.compose.project": first_project}},
                {"id": "second-compose", "name": f"{second_project}-hub-1",
                 "labels": {"com.docker.compose.project": second_project}},
                {"id": "first-registry", "name": first["registry"], "labels": {}},
                {"id": "second-registry", "name": second["registry"], "labels": {}},
                {"id": "first-peek", "name": f"{first_project}-peek", "labels": {}},
                {"id": "second-restore", "name": f"{second_project}-restore", "labels": {}},
                {"id": "first-helper", "name": "helper-1",
                 "labels": {"io.github.fenicu.canterlot.update-project": first_project}},
                {"id": "first-lookalike", "name": f"{first_project}-peek-extra", "labels": {}},
                {"id": "foreign-label", "name": "foreign",
                 "labels": {"io.github.fenicu.canterlot.update-project": first_project + ",x"}},
                {"id": "unrelated", "name": "keep-me", "labels": {}},
            ],
            "volumes": {
                f"{first_project}_hub-etc": {"com.docker.compose.project": first_project},
                f"{second_project}_hub-etc": {"com.docker.compose.project": second_project},
                first["registry_volume"]: {}, second["registry_volume"]: {},
                "someone-elses-volume": {},
            },
            "networks": {
                f"{first_project}_core": {"com.docker.compose.project": first_project},
                f"{second_project}_core": {"com.docker.compose.project": second_project},
                "someone-elses-network": {},
            },
            "tags": {tag: self.image(), "127.0.0.1:9/canterlot-hub:foreign": self.image("b")},
        }
        found = ownership.scan(data, run=fake_docker(state))
        self.assertEqual({item["id"] for item in found["containers"]},
                         {"first-compose", "second-compose", "first-registry", "second-registry",
                          "first-peek", "second-restore", "first-helper"})
        self.assertIn(first["registry"], {item["name"] for item in found["containers"]})
        self.assertEqual(found["volumes"], [f"{first_project}_hub-etc",
                                            f"{second_project}_hub-etc",
                                            first["registry_volume"], second["registry_volume"]])
        self.assertEqual(set(found["networks"]), {f"{first_project}_core",
                                                  f"{second_project}_core"})
        self.assertEqual(found["tags"], [tag])
        self.assertEqual(found["work"], [])

        result = ownership.cleanup(data, run=fake_docker(state))
        self.assertTrue(result["ok"], result)
        self.assertEqual({row["id"] for row in state["containers"]},
                         {"first-lookalike", "foreign-label", "unrelated"})
        self.assertEqual(set(state["volumes"]), {"someone-elses-volume"})
        self.assertEqual(set(state["networks"]), {"someone-elses-network"})
        self.assertEqual(set(state["tags"]), {"127.0.0.1:9/canterlot-hub:foreign"})

    def test_a_repointed_tag_is_never_removed(self):
        data = self.header()
        worker = self.add_worker(data)
        tag = self.tag(worker)
        ownership.register_resource(data, 0, "tag", tag, image_id=self.image())
        state = {"containers": [], "volumes": {}, "networks": {},
                 "tags": {tag: self.image("b")}}
        result = ownership.cleanup(data, run=fake_docker(state))
        self.assertFalse(result["ok"])
        self.assertIn("refusing to remove", " ".join(result["errors"]))
        self.assertEqual(state["tags"], {tag: self.image("b")})

    def test_cleanup_reports_a_leftover_instead_of_claiming_success(self):
        data = self.header()
        worker = self.add_worker(data)
        project = worker["project"]
        state = {
            "containers": [{"id": "stuck", "name": f"{project}-hub-1",
                            "labels": {"com.docker.compose.project": project}}],
            "volumes": {}, "networks": {}, "tags": {},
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
        state = {"containers": [], "volumes": {}, "networks": {}, "tags": {}}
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
            {"containers": [], "volumes": {}, "networks": {}, "tags": {}}))
        self.assertTrue(result["ok"], result)
        self.assertFalse(inside.exists())

    def test_reused_subnets_and_ports_are_rejected(self):
        data = self.header()
        self.add_worker(data, index=0)
        second = self.add_worker(data, index=1)
        second["subnets"] = list(data["workers"][0]["subnets"])
        with self.assertRaises(ownership.OwnershipError):
            ownership.validate(data, tmpdir=self.root)
        second["subnets"] = ["172.30.205.0/24"]
        second["registry_port"] = data["workers"][0]["registry_port"]
        with self.assertRaises(ownership.OwnershipError):
            ownership.validate(data, tmpdir=self.root)


class Lifetime(unittest.TestCase):
    def test_the_directory_lock_rejects_a_second_holder(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-parallel.") as tmp:
            first = ownership.LifetimeLock(Path(tmp))
            second = ownership.LifetimeLock(Path(tmp))
            self.assertTrue(first.acquire())
            self.assertFalse(second.acquire())
            first.close()
            self.assertTrue(second.acquire())
            second.close()

    def test_recover_and_a_second_start_are_refused_while_the_lock_is_held(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-parallel.") as tmp:
            report = Path(tmp) / "report.json"
            lock = ownership.LifetimeLock(Path(tmp))
            self.assertTrue(lock.acquire())
            try:
                args = argparse.Namespace(report=report, check_ownership=True, recover=False)
                self.assertEqual(checks.recover(args), 2)
                args = argparse.Namespace(jobs=2, allow_skip=[])
                self.assertEqual(checks.run_parallel(
                    args, report, None, ["fresh_bootstrap"], report, {}, Path(tmp) / "logs",
                    0.0, lambda: None), 2)
            finally:
                lock.close()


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
        self.requests = []

        def free_subnets(count):
            self.requests.append(count)
            return list(pool[:count])

        with mock.patch.object(checks, "shared_prepare", return_value=shared), \
                mock.patch.object(checks.d, "free_subnets", side_effect=free_subnets), \
                mock.patch.object(checks, "image_version", return_value="9.9.9"), \
                mock.patch.object(checks, "run_group", side_effect=run_group), \
                mock.patch.object(checks.own, "cleanup",
                                  return_value=cleanup or {"ok": True, "errors": [], "removed": {},
                                                          "remaining": {}}):
            code = checks.run_parallel(args, self.images, None, selected, report_path, report,
                                       self.root / "logs", 0.0, write_report)
        return code, report, report_path

    def result(self, spec, complete=True, names=None, error=None):
        checks.own.atomic_write_json(Path(spec["result"]), {
            "index": spec["index"], "nonce": spec["nonce"], "group": spec["group"],
            "token": spec["token"], "complete": complete, "error": error,
            "cases": [{"name": name, "status": "passed", "duration_seconds": 0.1}
                      for name in (names if names is not None else spec["cases"])],
        })

    def test_cases_are_merged_in_list_order_and_the_ownership_file_is_finished(self):
        selected = [name for name in checks.CASES
                    if name in ("fresh_bootstrap", "signin_link", "offline_first_start",
                                "updater_cross_version")]

        def group(spec):
            self.result(spec)

        code, report, report_path = self.invoke(selected, group)
        self.assertEqual(code, 0, report)
        self.assertEqual([entry["name"] for entry in report["cases"]], selected)
        self.assertEqual(report["selected"], selected)
        self.assertEqual(self.requests, [2 * 3], "subnets are requested exactly once")
        ownership_path = Path(str(report_path) + ".ownership.json")
        self.assertTrue(ownership_path.is_file())
        data = json.loads(ownership_path.read_text())
        self.assertEqual(data["status"], "cleaned")
        self.assertEqual(data["ok"], True)
        self.assertEqual(data["cleanup"]["ok"], True)
        self.assertFalse(data["cleanup"]["errors"])
        self.assertFalse(data["cleanup"]["remaining"])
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

    def test_subnets_are_allocated_once_and_never_recycled(self):
        selected = list(checks.CASES)
        pool = [f"172.30.{200 + index}" for index in range(30)]

        def group(spec):
            self.result(spec)

        code, report, _ = self.invoke(selected, group, jobs=2, subnets=pool)
        self.assertEqual(code, 0, report.get("errors", report))
        self.assertEqual([entry["name"] for entry in report["cases"]], selected)
        self.assertEqual(self.requests, [2 * 11])

    def test_too_few_free_subnets_fail_before_any_child(self):
        selected = ["fresh_bootstrap", "offline_first_start", "updater_cross_version"]
        called = []

        def group(spec):
            called.append(spec)

        code, report, _ = self.invoke(selected, group, jobs=2,
                                      subnets=[f"172.30.{200 + index}" for index in range(4)])
        self.assertEqual(code, 2)
        self.assertEqual(called, [])
        self.assertEqual(report["cases"], [])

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
            self.result(spec, complete=False, names=["fresh_bootstrap"], error="killed")
            os._exit(7)

        code, report, _ = self.invoke(selected, group, jobs=1)
        self.assertEqual(code, 1, report)
        by_name = {entry["name"]: entry for entry in report["cases"]}
        self.assertEqual([entry["name"] for entry in report["cases"]], selected)
        self.assertEqual(by_name["fresh_bootstrap"]["status"], "passed")
        self.assertEqual(by_name["signin_link"]["status"], "failed")
        self.assertIn("worker exited", by_name["signin_link"]["reason"])
        self.assertFalse(report["ok"])

    def test_a_single_job_cleanup_failure_is_not_green(self):
        selected = ["fresh_bootstrap"]

        def group(spec):
            self.result(spec)

        failed = {"ok": False, "errors": ["project teardown failed"],
                  "removed": {}, "remaining": {"containers": ["stuck"]}}
        code, report, _ = self.invoke(selected, group, jobs=1, cleanup=failed)
        self.assertEqual(code, 1, report)
        self.assertFalse(report["ok"])
        self.assertFalse(report["cleanup"]["ok"])
        self.assertIn("teardown failed", " ".join(report["cleanup"]["errors"]))

    def test_a_foreign_worker_result_is_not_accepted(self):
        path = self.root / "foreign.json"
        path.write_text(json.dumps({"index": 0, "nonce": "a" * 18, "group": "main",
                                    "token": "b" * 16, "complete": True,
                                    "cases": [{"name": "fresh_bootstrap", "status": "passed"}]}))
        spec = {"index": 0, "nonce": "a" * 18, "group": "main", "token": "c" * 16,
                "result": str(path)}
        result = checks._worker_result(path, spec)
        self.assertFalse(result["complete"])
        self.assertIn("does not belong", result["error"])

    def test_an_active_worker_or_parent_blocks_recovery(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-parallel.") as tmp:
            data = ownership.new_header(report=Path(tmp) / "report.json",
                                        base_nonce="0123456789abcdef", jobs=1,
                                        images_sha256="a" * 64, previous_images_sha256=None,
                                        tmpdir=Path(tmp).resolve())
            self.assertIn("parent", ownership.active_processes(data))
            data["parent"]["pid"] = 99999999
            worker = ownership.new_worker(data, index=0, nonce="0123456789abcdef00",
                                          group="main", work=Path(tmp) / "aio-test-e2e.0123456789abcdef00.work",
                                          ports=[41000, 41001, 41002], registry_port=41009,
                                          subnets=["172.30.200.0/24"])
            worker["cases"] = ["fresh_bootstrap"]
            worker["pid"] = os.getpid()
            worker["pid_start"] = ownership.process_start(os.getpid())
            ownership.add_worker(data, worker)
            self.assertEqual(ownership.active_processes(data), [0])


if __name__ == "__main__":
    unittest.main(verbosity=2)
