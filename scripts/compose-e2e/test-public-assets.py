#!/usr/bin/env python3
"""Регрессия: серверы e2e получают публичную проекцию, а исходный кэш остаётся приватным.

Локальный реестр npm и сервер выпусков работают в compose от `65534:65534` и видят
только свои каталоги на чтение. Вызывающая оболочка с `umask 077` не должна ни менять
права своего кэша, ни отдавать серверу посторонние файлы: проекция создаётся в новом
каталоге, содержит только проверенные по lock-файлам архивы и известные файлы выпуска.
Отдельно проверяется объединение наборов lock-файлов кандидата и прежнего выпуска
(извлечение из образа по id и отказ на разные integrity) и читаемость входов установки
для updater от 0:980 с `cap_drop: ALL`, который не имеет DAC_OVERRIDE.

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
import tarfile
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
# Архив, который есть только в lock-файле прежнего выпуска: обновление с него обязано
# найти его в публичной проекции, хотя lock-файлов кандидата он не касается.
PREVIOUS_ARCHIVES = {"previous-only/-/previous-1.0.0.tgz": b"previous archive\n"}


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


def project(cache, locks, public, *, extra_locks=()):
    args = [HERE / "npm-cache.sh", "--cache", cache]
    for root in (locks, *extra_locks):
        args += ["--locks", root]
    return run(args + ["--public", public])


def write_lock_set(directory, name, archives):
    """Один набор lock-файлов: <directory>/<name>/package-lock.json с архивами."""
    lock = Path(directory) / name
    lock.mkdir(parents=True)
    packages = {"": {"name": "app", "version": "1.0.0"}}
    for relative, data in archives.items():
        packages[f"node_modules/{relative}"] = {
            "version": "1.0.0",
            "resolved": f"https://registry.npmjs.org/{relative}",
            "integrity": integrity(data),
        }
    (lock / "package-lock.json").write_text(
        json.dumps({"lockfileVersion": 3, "packages": packages})
    )
    return Path(directory)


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

    def test_union_of_candidate_and_previous_locks_projects_previous_archives(self):
        """Обновление ставит CLI прежнего выпуска: их архивы идут в ту же проекцию."""
        with tempfile.TemporaryDirectory(prefix="aio-test-union.") as tmp:
            root = Path(tmp)
            cache = root / "cache"
            with umask(0o077):
                for relative, data in {**ARCHIVES, **PREVIOUS_ARCHIVES}.items():
                    path = cache / relative
                    path.parent.mkdir(parents=True)
                    path.write_bytes(data)
                    path.chmod(0o600)
                candidate = write_lock_set(root / "candidate", "codex", ARCHIVES)
                previous = write_lock_set(root / "previous", "codex", PREVIOUS_ARCHIVES)
                public = root / "public"
                project(cache, candidate, public, extra_locks=[previous])
            assert_public_tree(public)
            for relative, data in {**ARCHIVES, **PREVIOUS_ARCHIVES}.items():
                self.assertEqual((public / relative).read_bytes(), data, relative)
                self.assertEqual(mode(cache / relative), 0o600, relative)

    def test_one_archive_with_two_integrities_is_refused(self):
        """Один URL с разными digest — не повод выбрать один из них молча."""
        with tempfile.TemporaryDirectory(prefix="aio-test-conflict.") as tmp:
            root = Path(tmp)
            clashing = {"plain/-/plain-1.0.0.tgz": b"plain archive\n"}
            other = {"plain/-/plain-1.0.0.tgz": b"different bytes\n"}
            with umask(0o077):
                candidate = write_lock_set(root / "candidate", "codex", clashing)
                previous = write_lock_set(root / "previous", "codex", other)
            done = subprocess.run(
                [str(HERE / "npm-cache.sh"), "--cache", root / "cache",
                 "--locks", candidate, "--locks", previous, "--public", root / "public"],
                capture_output=True, text=True, check=False)
            self.assertNotEqual(done.returncode, 0, done.stdout)
            self.assertIn("conflicting integrity", done.stderr)
            self.assertFalse((root / "public").exists())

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


def acl(path):
    return run(["getfacl", "-cp", str(path)]).stdout


def make_install(root):
    """Каталог установки под umask 077: известные входы, .env, посторонние записи."""
    install = root / "stack"
    outside = root / "outside.txt"
    with umask(0o077):
        install.mkdir()
        for name in checks.d.UPDATER_INPUTS:
            (install / name).write_text(f"# {name}\n")
        (install / ".env").write_text("CANTERLOT_UID=1000\n")
        nested = install / "nested"
        nested.mkdir()
        (nested / "note.txt").write_text("note\n")
        (install / "unknown.bin").write_bytes(b"keep me\n")
        outside.write_text("outside\n")
        (install / "link").symlink_to(outside)
    return install, nested, outside


class InstallInputs(unittest.TestCase):
    """Только входы из списка; .env — приватный, посторонние записи не меняются."""

    def test_scoped_access_leaves_unknown_files_directories_and_symlinks_alone(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-inputs.") as tmp:
            root = Path(tmp)
            install, nested, outside = make_install(root)
            env = install / ".env"
            unknown = install / "unknown.bin"
            note = nested / "note.txt"
            before = {path: mode(path) for path in (env, unknown, nested, note, outside)}
            install_before = mode(install)
            checks.make_updater_inputs_readable(install)
            # Корень и невыпускные входы: доступ только через ACL для uid 0.
            self.assertEqual(mode(install) & 0o007, 0)
            self.assertRegex(acl(install), r"(?m)^user:(root|0):r-x$")
            override = install / "compose.override.yaml"
            self.assertEqual(mode(override) & 0o007, 0)
            self.assertRegex(acl(override), r"(?m)^user:(root|0):r--$")
            # Файлы выпуска — 0644, как установка: helper сохраняет режим при замене.
            self.assertEqual(mode(install / "compose.yaml"), 0o644)
            # .env остаётся только для владельца и uid 0; группа и «остальные» — без прав.
            self.assertEqual(mode(env) & 0o007, 0)
            env_acl = acl(env)
            self.assertRegex(env_acl, r"(?m)^user:(root|0):r--$")
            self.assertRegex(env_acl, r"(?m)^group::---$")
            self.assertRegex(env_acl, r"(?m)^other::---$")
            # Посторонние записи сохраняют режим и содержимое.
            self.assertEqual(mode(unknown), before[unknown])
            self.assertEqual(unknown.read_bytes(), b"keep me\n")
            self.assertEqual(mode(nested), before[nested])
            self.assertEqual(mode(note), before[note])
            self.assertEqual(note.read_text(), "note\n")
            link = install / "link"
            self.assertTrue(link.is_symlink())
            self.assertEqual(os.readlink(link), str(outside))
            self.assertEqual(mode(outside), before[outside])
            self.assertEqual(outside.read_text(), "outside\n")
            self.assertNotEqual(mode(install), install_before)  # ACL-mask, not «остальные»
            self.assertEqual(mode(install) & 0o007, 0)

    def test_symlink_or_hardlinked_input_is_refused_before_any_change(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-inputs-link.") as tmp:
            root = Path(tmp)
            install, _, outside = make_install(root)
            with self.assertRaises(checks.Failure) as error:
                checks.make_updater_inputs_readable(install, ["link"])
            self.assertIn("regular file", str(error.exception))
            self.assertTrue((install / "link").is_symlink())
            self.assertEqual(mode(outside), 0o600)
            with umask(0o077):
                hard = install / "hard"
                hard.write_bytes(b"shared\n")
                other = root / "other"
                os.link(hard, other)
            with self.assertRaises(checks.Failure) as error:
                checks.make_updater_inputs_readable(install, ["hard"])
            self.assertIn("hardlink", str(error.exception))
            self.assertEqual(mode(hard), 0o600)
            self.assertEqual(mode(other), 0o600)
            self.assertEqual(other.read_bytes(), b"shared\n")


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

    def test_cap_drop_all_updater_reads_only_the_scoped_inputs(self):
        """Updater (0:980) и его config (0:0) читают входы, посторонний uid — нет."""
        with tempfile.TemporaryDirectory(prefix="aio-test-inputs-docker.") as tmp:
            root = Path(tmp)
            install, _, _ = make_install(root)
            checks.make_updater_inputs_readable(install)
            for user in ("0:980", "0:0"):
                done = run([
                    "docker", "run", "--rm", "--network", "none", "--user", user,
                    "--cap-drop", "ALL", "--read-only", "-v", f"{install}:/install:ro",
                    "--entrypoint", "sh", IMAGE, "-c",
                    "cat /install/compose.yaml /install/.env",
                ])
                self.assertIn("# compose.yaml", done.stdout, user)
                self.assertIn("CANTERLOT_UID=1000", done.stdout, user)
            reader = os.getuid() + 1 or 1
            for name in (".env", "unknown.bin"):
                done = subprocess.run([
                    "docker", "run", "--rm", "--network", "none",
                    "--user", f"{reader}:{reader}", "--cap-drop", "ALL", "--read-only",
                    "-v", f"{install}:/install:ro", "--entrypoint", "cat", IMAGE,
                    f"/install/{name}",
                ], capture_output=True, text=True, check=False)
                self.assertNotEqual(done.returncode, 0, f"{name} was readable by uid {reader}")
                self.assertIn("Permission denied", done.stderr, name)

    def test_replaced_release_file_keeps_updater_access(self):
        """Helper заменяет файл с тем же режимом и без ACL: 0644 переживает замену."""
        with tempfile.TemporaryDirectory(prefix="aio-test-inputs-replace.") as tmp:
            install, _, _ = make_install(Path(tmp))
            checks.make_updater_inputs_readable(install)
            compose = install / "compose.yaml"
            with umask(0o077):
                temporary = install / ".compose.yaml.new"
                temporary.write_text("# canterlot 1.0.1: test\n")
                os.chmod(temporary, mode(compose))
            os.replace(temporary, compose)
            done = run([
                "docker", "run", "--rm", "--network", "none", "--user", "0:980",
                "--cap-drop", "ALL", "--read-only", "-v", f"{install}:/install:ro",
                "--entrypoint", "cat", IMAGE, "/install/compose.yaml",
            ])
            self.assertIn("# canterlot 1.0.1: test", done.stdout)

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


CLI_LOCK = json.dumps({
    "lockfileVersion": 3,
    "packages": {
        "": {"name": "@openai/codex", "version": "0.1.2"},
        "node_modules/@openai/codex": {
            "version": "0.1.2",
            "resolved": "https://registry.npmjs.org/@openai/codex/-/codex-0.1.2.tgz",
            "integrity": "sha512-AAAA",
        },
    },
})


def cli_manifest(lock="locks/codex/package-lock.json", version="0.1.2"):
    return json.dumps({"clis": [{
        "name": "codex", "package": "@openai/codex", "version": version,
        "bin": "codex", "lock": lock,
    }]})


@unittest.skipUnless(docker_works(), "docker daemon is not available")
class LockExtraction(unittest.TestCase):
    """Lock-файлы прежнего воркера берутся из его образа, а не из mutable-тега."""

    def image(self, root, manifest, locks, extra=(), links=()):
        rootfs = root / "rootfs"
        cli = rootfs / "usr/share/canterlot"
        cli.mkdir(parents=True)
        if manifest is not None:
            (cli / "cli-manifest.json").write_text(manifest)
        for relative, text in locks.items():
            path = cli / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        for relative, data in extra:
            path = cli / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        for relative, target in links:
            path = cli / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.symlink_to(target)
        archive = root / "rootfs.tar"
        with tarfile.open(archive, "w") as tar:
            tar.add(rootfs, arcname=".")
        with archive.open("rb") as stream:
            done = subprocess.run(
                ["docker", "import", "--change", 'CMD ["true"]', "-"],
                stdin=stream, capture_output=True, text=True, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        image = done.stdout.strip()
        self.addCleanup(
            lambda: subprocess.run(["docker", "rmi", "-f", image], capture_output=True, check=False)
        )
        return image

    def test_extracts_only_the_verified_lock_files_by_image_id(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-locks.") as tmp:
            root = Path(tmp)
            image = self.image(root, cli_manifest(),
                               {"locks/codex/package-lock.json": CLI_LOCK},
                               extra=[("private.txt", b"private\n")])
            target = root / "locks"
            checks.extract_cli_locks(image, target, name="extract")
            self.assertEqual(
                sorted(str(path.relative_to(target)) for path in target.rglob("*") if path.is_file()),
                ["codex/package-lock.json"])
            self.assertEqual((target / "codex/package-lock.json").read_text(), CLI_LOCK)
            self.assertFalse((target / "private.txt").exists())

    def test_unsafe_or_dot_lock_component_in_the_manifest_is_refused(self):
        for lock in ("../escape/package-lock.json",
                     "locks/./package-lock.json",
                     "locks/../package-lock.json"):
            with self.subTest(lock=lock), \
                    tempfile.TemporaryDirectory(prefix="aio-test-locks.") as tmp:
                root = Path(tmp)
                image = self.image(root, cli_manifest(lock=lock), {})
                with self.assertRaises(checks.Failure) as error:
                    checks.extract_cli_locks(image, root / "locks", name="unsafe")
                self.assertIn("lock", str(error.exception))
                self.assertFalse((root / "locks").exists())

    def test_symlinked_manifest_or_lock_is_refused_before_reading(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-locks.") as tmp:
            root = Path(tmp)
            image = self.image(root, None, {"private/real.json": cli_manifest()},
                               links=[("cli-manifest.json", "private/real.json")])
            with self.assertRaises(checks.Failure) as error:
                checks.extract_cli_locks(image, root / "manifest", name="manifest-link")
            self.assertIn("regular file", str(error.exception))
        with tempfile.TemporaryDirectory(prefix="aio-test-locks.") as tmp:
            root = Path(tmp)
            image = self.image(root, cli_manifest(), {"locks/codex/real.json": CLI_LOCK},
                               links=[("locks/codex/package-lock.json", "real.json")])
            with self.assertRaises(checks.Failure) as error:
                checks.extract_cli_locks(image, root / "lock", name="lock-link")
            self.assertIn("regular file", str(error.exception))

    def test_a_tag_is_not_an_immutable_image(self):
        with tempfile.TemporaryDirectory(prefix="aio-test-locks.") as tmp:
            with self.assertRaises(checks.Failure):
                checks.extract_cli_locks("canterlot-aio-worker:latest", Path(tmp) / "locks",
                                         name="tag")


if __name__ == "__main__":
    unittest.main()
