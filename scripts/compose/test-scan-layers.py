#!/usr/bin/env python3
"""Самотест scripts/compose/scan-layers.py.

Архивы `docker image save` собираются здесь же, в памяти: так проверяются правила,
удаление в верхнем слое (whiteout) и сжатые слои без docker. Если docker есть, ещё
собираются два образа FROM scratch с тегами aio-test-scan-*: с подложенным пакетом
скан обязан упасть, чистый — пройти; образы удаляются по тегу.

    python3 scripts/compose/test-scan-layers.py [-q]
"""

import gzip
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCANNER = Path(__file__).resolve().parent / 'scan-layers.py'


def layer(files, compress=False):
    """Байты tar-слоя: {путь: (содержимое, режим)}; содержимое None — каталог."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode='w') as tar:
        for name, (data, mode) in files.items():
            info = tarfile.TarInfo(name)
            info.mode = mode
            if data is None:
                info.type = tarfile.DIRTYPE
                tar.addfile(info)
            else:
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
    raw = buf.getvalue()
    return gzip.compress(raw, mtime=0) if compress else raw


def archive(path, layers):
    """Архив в форме `docker image save`: manifest.json и слои в blobs/sha256."""
    entries = {}
    names = []
    for index, data in enumerate(layers):
        name = f'blobs/sha256/{index:064x}'
        entries[name] = data
        names.append(name)
    entries['manifest.json'] = json.dumps(
        [{'Config': 'blobs/sha256/' + 'f' * 64, 'RepoTags': ['fixture:1'], 'Layers': names}]
    ).encode()
    entries['blobs/sha256/' + 'f' * 64] = b'{}'
    with tarfile.open(path, 'w') as tar:
        for name, data in entries.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))


def scan(*args):
    return subprocess.run(
        [sys.executable, '-I', str(SCANNER), *args], capture_output=True, text=True, check=False
    )


BASE = {
    'usr/': (None, 0o755),
    'usr/bin/': (None, 0o755),
    'usr/bin/env': (b'#!', 0o755),
    'usr/local/bin/canterlot-worker': (b'\x7fELF', 0o755),
    'usr/share/canterlot/locks/claude/package-lock.json': (b'{}', 0o644),
    'usr/share/canterlot/cli-manifest.json': (b'{}', 0o644),
    # Имена CLI в тексте и в неисполняемых файлах — не находка.
    'usr/share/doc/pi': (b'text', 0o644),
    'usr/local/lib/node_modules/npm/package.json': (b'{}', 0o644),
}


class ArchiveRules(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory(prefix='aio-scan-')
        self.addCleanup(self.dir.cleanup)

    def run_layers(self, *layers):
        path = os.path.join(self.dir.name, 'image.tar')
        archive(path, list(layers))
        return scan('--archive', path)

    def assert_hit(self, files, needle, compress=False):
        result = self.run_layers(layer(BASE), layer(files, compress))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(needle, result.stdout)

    def test_clean_image_passes(self):
        result = self.run_layers(layer(BASE), layer(BASE, compress=True))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('clean', result.stdout)

    def test_package_directories_fail(self):
        for path in (
            'home/canterlot/.local/share/canterlot-cli/claude/current/node_modules/@anthropic-ai/claude-code/package.json',
            'usr/lib/node_modules/@anthropic-ai/claude-code-linux-x64/claude',
            'opt/node_modules/@openai/codex/package.json',
            'opt/node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/codex/codex',
            'opt/node_modules/@opencode/cli-linux-x64/package.json',
            'opt/node_modules/opencode-ai/package.json',
            'opt/node_modules/opencode-linux-x64/bin/opencode',
            'opt/node_modules/@earendil-works/pi-coding-agent/package.json',
        ):
            with self.subTest(path=path):
                self.assert_hit({path: (b'x', 0o644)}, path)

    def test_binaries_fail(self):
        for path in (
            'usr/local/bin/claude',
            'root/.local/bin/claude.exe',
            'usr/bin/codex',
            'usr/local/bin/opencode',
            'usr/local/bin/pi',
        ):
            with self.subTest(path=path):
                self.assert_hit({path: (b'\x7fELF', 0o755)}, path)

    def test_docker_cli_fails_outside_the_updater_image(self):
        for path in (
            'usr/bin/docker',
            'usr/local/bin/docker',
            'usr/bin/docker-compose',
            'usr/libexec/docker/cli-plugins/docker-compose',
            'usr/lib/docker/cli-plugins/docker-compose',
        ):
            with self.subTest(path=path):
                self.assert_hit({path: (b'\x7fELF', 0o755)}, path)

    def test_docker_cli_is_allowed_only_with_the_flag(self):
        path = os.path.join(self.dir.name, 'image.tar')
        archive(path, [layer(BASE), layer({'usr/bin/docker': (b'\x7fELF', 0o755)})])
        refused = scan('--archive', path)
        self.assertEqual(refused.returncode, 1, refused.stdout + refused.stderr)
        allowed = scan('--allow-docker', '--archive', path)
        self.assertEqual(allowed.returncode, 0, allowed.stdout + allowed.stderr)
        self.assertIn('clean', allowed.stdout)

    def test_allow_docker_does_not_allow_agent_cli(self):
        path = os.path.join(self.dir.name, 'image.tar')
        archive(path, [layer({'usr/local/bin/codex': (b'\x7fELF', 0o755)})])
        result = scan('--allow-docker', '--archive', path)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn('codex', result.stdout)

    def test_npm_cache_and_archives_fail(self):
        for path in (
            'home/canterlot/.npm/_cacache/content-v2/sha512/ab/cd/0123',
            'root/.npm/_cacache/index-v5/00/11/2233',
            'tmp/claude-code-2.1.332.tgz',
            'srv/cache/anything.tgz',
        ):
            with self.subTest(path=path):
                self.assert_hit({path: (b'x', 0o644)}, path)

    def test_deleted_in_upper_layer_still_fails(self):
        planted = 'opt/node_modules/@anthropic-ai/claude-code/cli.js'
        result = self.run_layers(
            layer(BASE),
            layer({planted: (b'x', 0o644)}, compress=True),
            layer({'opt/node_modules/@anthropic-ai/.wh.claude-code': (b'', 0o644)}),
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(planted, result.stdout)
        self.assertIn('whiteout', result.stdout)

    def test_opaque_whiteout_alone_is_reported(self):
        self.assert_hit({'opt/node_modules/@openai/codex/.wh..wh..opq': (b'', 0o644)}, 'whiteout')

    def test_unreadable_layer_fails_closed(self):
        result = self.run_layers(layer(BASE), b'(\xb5/\xfd' + b'\0' * 64)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('clean', result.stdout)


def docker_works():
    # Одной команды docker мало: в контейнере гейта она есть, а демона нет.
    if not shutil.which('docker'):
        return False
    return subprocess.run(['docker', 'info'], capture_output=True, check=False).returncode == 0


@unittest.skipUnless(docker_works(), 'docker daemon is not available')
class DockerFixture(unittest.TestCase):
    """Настоящий `docker image save`: образ FROM scratch, без скачивания баз."""

    def build(self, tag, files):
        context = tempfile.TemporaryDirectory(prefix='aio-scan-ctx-')
        self.addCleanup(context.cleanup)
        root = Path(context.name, 'root')
        for name, data in files.items():
            target = root / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
            target.chmod(0o755)
        Path(context.name, 'Dockerfile').write_text('FROM scratch\nCOPY root/ /\n')
        self.addCleanup(
            subprocess.run, ['docker', 'image', 'rm', '-f', tag], capture_output=True, check=False
        )
        built = subprocess.run(
            ['docker', 'build', '-q', '-t', tag, context.name],
            capture_output=True, text=True, check=False,
        )
        if built.returncode != 0:
            self.fail(f'docker build {tag} failed: {built.stderr.strip()}')

    def test_planted_package_fails_and_clean_passes(self):
        suffix = os.getpid()
        planted = f'aio-test-scan-planted:{suffix}'
        clean = f'aio-test-scan-clean:{suffix}'
        self.build(planted, {
            'usr/local/bin/canterlot-worker': b'x',
            'usr/lib/node_modules/@openai/codex/bin/codex.js': b'x',
        })
        self.build(clean, {'usr/local/bin/canterlot-worker': b'x'})
        bad = scan(planted)
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
        self.assertIn('@openai/codex', bad.stdout)
        good = scan(clean)
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)


if __name__ == '__main__':
    unittest.main()
