#!/usr/bin/env python3
"""Регрессия: серверы e2e получают публичную проекцию, а исходный кэш остаётся приватным.

Локальный реестр npm и сервер выпусков работают в compose от `65534:65534` и видят
только свои каталоги на чтение. Вызывающая оболочка с `umask 077` не должна ни менять
права своего кэша, ни отдавать серверу посторонние файлы: проекция создаётся в новом
каталоге, содержит только проверенные по lock-файлам архивы и известные файлы выпуска.

Проверки без docker смотрят проекцию и сохранность исходников; проверки с docker
поднимают те же образ и команды, что compose.test.yaml, от 65534 и запрашивают файлы
по HTTP. Без демона docker или образа эти проверки пропускаются.
"""

import base64
import contextlib
import hashlib
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import checks  # noqa: E402

OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
IMAGE = checks.TOOL_IMAGE
SERVICE_USER = "65534:65534"
ARCHIVES = {
    "plain/-/plain-1.0.0.tgz": b"plain archive\n",
    "@scope/pkg/-/pkg-2.0.0.tgz": b"scoped archive\n",
}
SENTINEL = b"private sentinel\n"


def run(args, *, env=None):
    done = subprocess.run(
        [str(arg) for arg in args], capture_output=True, text=True, env=env, errors="replace"
    )
    if done.returncode != 0:
        raise AssertionError(
            f"{' '.join(str(arg) for arg in args)} exited {done.returncode}:\n"
            f"{done.stdout}{done.stderr}"
        )
    return done


def mode(path):
    return Path(path).stat().st_mode & 0o777


@contextlib.contextmanager
def umask(value):
    previous = os.umask(value)
    try:
        yield
    finally:
        os.umask(previous)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def docker_works():
    return shutil.which("docker") is not None and subprocess.run(
        ["docker", "info"], capture_output=True, check=False).returncode == 0


def image_present():
    return docker_works() and subprocess.run(
        ["docker", "image", "inspect", IMAGE], capture_output=True, check=False).returncode == 0


def wait_http(url, *, timeout=30):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            with OPENER.open(url, timeout=2) as reply:
                if reply.status == 200:
                    return reply.read()
        except (OSError, urllib.error.URLError) as error:
            last = error
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {url}: {last}")


def assert_public_tree(root):
    assert mode(root) == 0o755, (root, oct(mode(root)))
    for path in Path(root).rglob("*"):
        assert mode(path) == (0o644 if path.is_file() else 0o755), (path, oct(mode(path)))


def integrity(data):
    return "sha512-" + base64.b64encode(hashlib.sha512(data).digest()).decode()


def make_cache(root, *, mode):
    cache = root / "cache"
    locks = root / "locks" / "app"
    locks.mkdir(parents=True)
    packages = {"": {"name": "app", "version": "1.0.0"}}
    for relative, data in ARCHIVES.items():
        path = cache / relative
        path.parent.mkdir(parents=True)
        path.write_bytes(data)
        path.chmod(mode)
        packages[f"node_modules/{relative}"] = {
            "version": "1.0.0",
            "resolved": f"https://registry.npmjs.org/{relative}",
            "integrity": integrity(data),
        }
    sentinel = cache / "private-sentinel.tgz"
    sentinel.write_bytes(SENTINEL)
    sentinel.chmod(0o600)
    (locks / "package-lock.json").write_text(
        json.dumps({"lockfileVersion": 3, "packages": packages})
    )
    return cache, locks.parent, sentinel


def project(cache, locks, public):
    return run([HERE / "npm-cache.sh", "--cache", cache, "--locks", locks, "--public", public])


class ReleaseFixture:
    """Два выпуска через настоящий checks.Releases, без docker-образов и render.sh."""

    def __init__(self, root):
        self.root = Path(root)
        self.previous = self.root / "previous-images.json"
        self.candidate = self.root / "candidate-images.json"
        self.previous.write_text(json.dumps({"hub": {"id": "sha256:previous"}}))
        self.candidate.write_text(json.dumps({"hub": {"id": "sha256:candidate"}}))
        versions = {str(self.previous): "1.0.0", str(self.candidate): "1.0.1"}
        self.real_run = checks.d.run

        def version(images, name="hub"):
            return versions[str(images)]

        stack = type("Stack", (), {})()
        stack.root = self.root
        stack.releases = self.root / "releases"

        class Context:
            def publish_images(self, images, version):
                return images

            def registry_address(self):
                return "127.0.0.1:1"

        with mock.patch.object(checks.d, "run", side_effect=self.fake_run), \
                mock.patch.object(checks, "image_version", side_effect=version), \
                umask(0o077):
            self.releases = checks.Releases(Context(), stack, self.previous, self.candidate)

    def fake_run(self, args, **kwargs):
        text = [str(arg) for arg in args]
        if text and text[0].endswith("scripts/compose/render.sh"):
            out = Path(text[text.index("--out") + 1])
            version = text[text.index("--version") + 1]
            out.mkdir(parents=True)
            for name in checks.RELEASE_FILES + ("env.example",):
                (out / name).write_text(
                    f"# canterlot {version}: test\n" if name.endswith(".yaml")
                    else f"{name} {version}\n"
                )
            (out / "not-published.txt").write_text("private\n")
            return subprocess.CompletedProcess(args, 0, "", "")
        return self.real_run(args, **kwargs)

    def assets(self):
        directory = self.releases.root / f"v{self.releases.v2}"
        return {name: (directory / name).read_bytes() for name in checks.RELEASE_PUBLIC}


class Projection(unittest.TestCase):
    def test_npm_projection_is_allowlisted_and_leaves_the_cache_alone(self):
        for cache_mode in (0o600, 0o644):
            with self.subTest(cache_mode=oct(cache_mode)), \
                    tempfile.TemporaryDirectory(prefix="aio-test-projection.") as tmp:
                root = Path(tmp)
                with umask(0o077):
                    cache, locks, sentinel = make_cache(root, mode=cache_mode)
                link = cache / "private-link"
                link.symlink_to(sentinel.name)
                public = root / "public"
                project(cache, locks, public)
                assert_public_tree(public)
                for relative, data in ARCHIVES.items():
                    self.assertEqual((cache / relative).read_bytes(), data, relative)
                    self.assertEqual(mode(cache / relative), cache_mode, relative)
                    self.assertEqual((public / relative).read_bytes(), data, relative)
                self.assertFalse((public / sentinel.name).exists(), sentinel.name)
                self.assertEqual(sentinel.read_bytes(), SENTINEL)
                self.assertEqual(mode(sentinel), 0o600)
                self.assertTrue(link.is_symlink())
                self.assertEqual(os.readlink(link), sentinel.name)

    def test_release_projection_contains_only_the_known_updater_files(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-release.") as tmp:
            fixture = ReleaseFixture(tmp)
            assert_public_tree(fixture.releases.root)
            for version in (fixture.releases.v1, fixture.releases.v2):
                directory = fixture.releases.root / f"v{version}"
                self.assertEqual(sorted(path.name for path in directory.iterdir()),
                                 sorted(checks.RELEASE_PUBLIC))
                self.assertFalse((directory / "not-published.txt").exists())
            fixture.releases.latest(fixture.releases.v1)
            self.assertEqual((fixture.releases.root / "latest").read_text(), "v1.0.0\n")
            fixture.releases.latest(fixture.releases.v2)


@unittest.skipUnless(image_present(), "docker daemon or the e2e python image is not available")
class DockerServing(unittest.TestCase):
    def start(self, *command, mounts, target, port):
        name = f"aio-test-public-{os.getpid()}-{free_port()}"
        args = [
            "docker", "run", "-d", "--rm", "--name", name, "--user", SERVICE_USER,
            "-p", f"127.0.0.1:{port}:{target}",
        ]
        for source, destination in mounts:
            args += ["-v", f"{source}:{destination}:ro"]
        run(args + list(command))
        self.addCleanup(
            lambda: subprocess.run(["docker", "rm", "-f", name], capture_output=True, check=False)
        )

    def test_npm_server_serves_projected_archives_and_denies_the_private_sentinel(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-npm-docker.") as tmp:
            root = Path(tmp)
            with umask(0o077):
                cache, locks, sentinel = make_cache(root, mode=0o600)
            public = root / "public"
            project(cache, locks, public)
            port = free_port()
            self.start(
                IMAGE, "python3", "-u", "-m", "http.server", "4873", "--directory", "/registry",
                mounts=[(public, "/registry")], target="4873", port=port,
            )
            base = f"http://127.0.0.1:{port}"
            wait_http(base + "/")
            for relative, data in ARCHIVES.items():
                with OPENER.open(f"{base}/{relative}", timeout=10) as reply:
                    self.assertEqual(reply.read(), data, relative)
            with self.assertRaises(urllib.error.HTTPError) as error:
                OPENER.open(f"{base}/{sentinel.name}", timeout=5)
            self.assertEqual(error.exception.code, 404)
            self.assertEqual(sentinel.read_bytes(), SENTINEL)
            self.assertEqual(mode(sentinel), 0o600)

    def test_release_server_serves_the_updater_assets_and_denies_unknown_files(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-release-docker.") as tmp:
            fixture = ReleaseFixture(tmp)
            with umask(0o077):
                context = checks.Context("unused", None)
            self.addCleanup(shutil.rmtree, context.work, True)
            port = free_port()
            self.start(
                IMAGE, "python3", "-u", "-B", "/e2e/release-server.py",
                "--root", "/releases", "--port", "8081",
                mounts=[(fixture.releases.root, "/releases"),
                        (context.scripts_dir(), "/e2e")], target="8081", port=port,
            )
            base = f"http://127.0.0.1:{port}"
            wait_http(base + "/healthz")
            latest = json.loads(wait_http(base + "/repos/o/r/releases/latest"))
            self.assertEqual(latest["tag_name"], f"v{fixture.releases.v2}")
            expected = fixture.assets()
            self.assertEqual(sorted(asset["name"] for asset in latest["assets"]), sorted(expected))
            for name, data in expected.items():
                url = (f"{base}/o/r/releases/download/v{fixture.releases.v2}/"
                       f"{urllib.parse.quote(name)}")
                with OPENER.open(url, timeout=10) as reply:
                    self.assertEqual(reply.read(), data, name)
                request = urllib.request.Request(url, method="HEAD")
                with OPENER.open(request, timeout=10) as reply:
                    self.assertEqual(reply.status, 200, name)
                    self.assertEqual(reply.read(), b"", name)
            with self.assertRaises(urllib.error.HTTPError) as error:
                OPENER.open(
                    f"{base}/o/r/releases/download/v{fixture.releases.v2}/not-published.txt",
                    timeout=5,
                )
            self.assertEqual(error.exception.code, 404)


if __name__ == "__main__":
    unittest.main()
