#!/usr/bin/env python3
"""Проверяет каждый слой образа: в публикуемых образах не должно быть агентских CLI.

Образ выгружается `docker image save`, и каждый слой читается целиком, а не итоговая
файловая система: файл, удалённый в верхнем слое (whiteout), всё равно лежит в нижнем и
уходит в реестр. Находки:

- каталоги npm-пакетов Claude Code, Codex, OpenCode и Pi, включая платформенные пакеты
  (`@anthropic-ai/claude-code-*`, `@openai/codex-*`, `@opencode/cli-*`, `opencode-*`);
- исполняемые файлы и ссылки с именами `claude`, `codex`, `codex-*`, `opencode`, `pi`;
- Docker CLI и его плагины (`docker`, `docker-compose`, `cli-plugins/docker-*`): они есть
  только в образе updater, которому сокет Docker нужен по устройству;
- кэш npm (`_cacache`) и любые архивы `*.tgz`;
- whiteout, который удаляет что-то из перечисленного: значит, ниже оно было.

Нечитаемый слой — ошибка, а не «чисто».

    scan-layers.py [--allow-docker] IMAGE...           образы по имени или id (нужен docker)
    scan-layers.py [--allow-docker] --archive FILE...  готовые архивы `docker image save`

`--allow-docker` снимает запрет только на Docker CLI: остальные находки остаются, и
выпуск передаёт его ровно для образа updater.

Код выхода: 0 — чисто, 1 — есть находки, 2 — образ или слой не прочитан.
"""

import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile

PACKAGE = re.compile(
    r'(^|/)node_modules/('
    r'@anthropic-ai/claude-code(-[^/]+)?'
    r'|@openai/codex(-[^/]+)?'
    r'|@opencode/cli(-[^/]+)?'
    r'|opencode-[^/]+'
    r'|@earendil-works/pi-coding-agent'
    r'|@mariozechner/pi-coding-agent'
    r')(/|$)'
)
BINARY = re.compile(r'^(claude|claude\.exe|codex|codex-.+|opencode|opencode\.exe|opencode2|pi)$')
DOCKER = re.compile(r'^(docker|docker-compose|dockerd|docker-proxy|docker-init)$')
DOCKER_PLUGIN = re.compile(r'(^|/)(cli-plugins|plugins)/docker-[^/]+$')
CACHE = re.compile(r'(^|/)_cacache(/|$)')
ZSTD_MAGIC = b'\x28\xb5\x2f\xfd'


class ScanError(Exception):
    pass


def classify(path, executable, allow_docker=False):
    """Причина находки для пути или None."""
    if PACKAGE.search(path):
        return 'cli package'
    if CACHE.search(path):
        return 'npm cache'
    base = path.rsplit('/', 1)[-1]
    if base.endswith('.tgz'):
        return 'package archive'
    if executable and BINARY.match(base):
        return 'cli binary'
    if not allow_docker:
        if executable and DOCKER.match(base):
            return 'docker cli'
        if DOCKER_PLUGIN.search(path):
            return 'docker cli plugin'
    return None


def whiteout_target(path):
    """Путь, который удаляет whiteout, или None для обычного файла."""
    head, _, base = path.rpartition('/')
    if base == '.wh..wh..opq':
        return head
    if base.startswith('.wh.'):
        return f'{head}/{base[4:]}' if head else base[4:]
    return None


def scan_layer(fileobj, label, hits, allow_docker=False):
    head = fileobj.read(4)
    fileobj.seek(0)
    if head == ZSTD_MAGIC:
        raise ScanError(f'{label}: zstd layers are not supported')
    count = 0
    try:
        with tarfile.open(fileobj=fileobj, mode='r:*') as tar:
            for member in tar:
                count += 1
                path = member.name
                while path.startswith(('./', '/')):
                    path = path[1:] if path[0] == '/' else path[2:]
                path = path.rstrip('/')
                target = whiteout_target(path)
                if target is not None:
                    reason = classify(target, executable=True, allow_docker=allow_docker)
                    if reason:
                        hits.append(f'{label}: {target} (whiteout of {reason})')
                    continue
                executable = (member.isfile() or member.issym() or member.islnk()) and bool(
                    member.mode & 0o111
                )
                reason = classify(path, executable, allow_docker=allow_docker)
                if reason:
                    hits.append(f'{label}: {path} ({reason})')
    except (tarfile.TarError, EOFError, OSError) as error:
        raise ScanError(f'{label}: unreadable layer: {error}') from error
    return count


def scan_archive(path, name, allow_docker=False):
    hits = []
    try:
        outer = tarfile.open(path, mode='r:')
    except (tarfile.TarError, OSError) as error:
        raise ScanError(f'{name}: unreadable image archive: {error}') from error
    with outer:
        try:
            manifest = json.load(outer.extractfile('manifest.json'))
        except (KeyError, ValueError, AttributeError) as error:
            raise ScanError(f'{name}: no manifest.json in the archive') from error
        layers = [layer for entry in manifest for layer in entry.get('Layers', [])]
        if not layers:
            raise ScanError(f'{name}: the archive lists no layers')
        entries = 0
        for index, layer_name in enumerate(layers, 1):
            try:
                fileobj = outer.extractfile(layer_name)
            except KeyError as error:
                raise ScanError(f'{name}: layer {layer_name} is missing') from error
            if fileobj is None:
                raise ScanError(f'{name}: layer {layer_name} is not a file')
            entries += scan_layer(fileobj, f'{name} layer {index}', hits, allow_docker)
    return hits, len(layers), entries


def scan_image(ref, allow_docker=False):
    with tempfile.TemporaryDirectory(prefix='scan-layers-') as tmp:
        path = os.path.join(tmp, 'image.tar')
        result = subprocess.run(
            ['docker', 'image', 'save', '-o', path, ref],
            capture_output=True, text=True, check=False,
        )
        if result.returncode != 0:
            raise ScanError(f'{ref}: docker image save failed: {result.stderr.strip()}')
        return scan_archive(path, ref, allow_docker)


def main(argv):
    archives = False
    allow_docker = False
    targets = []
    for arg in argv:
        if arg == '--archive':
            archives = True
        elif arg == '--allow-docker':
            allow_docker = True
        elif arg in ('-h', '--help'):
            print(__doc__)
            return 0
        else:
            targets.append(arg)
    if not targets:
        print('usage: scan-layers.py [--allow-docker] IMAGE... | --archive FILE...', file=sys.stderr)
        return 2
    found = False
    for target in targets:
        try:
            hits, layers, entries = (
                scan_archive(target, target, allow_docker)
                if archives
                else scan_image(target, allow_docker)
            )
        except ScanError as error:
            print(f'scan-layers: {error}', file=sys.stderr)
            return 2
        for hit in hits:
            print(f'HIT {hit}')
        if hits:
            found = True
            print(f'FAIL {target}: {len(hits)} hits in {layers} layers')
        else:
            note = ' (docker CLI allowed)' if allow_docker else ''
            print(f'clean {target}: {layers} layers, {entries} entries{note}')
    return 1 if found else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
