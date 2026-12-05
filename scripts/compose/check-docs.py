#!/usr/bin/env python3
"""Сверяет docs/deploy/compose.md с тем, что на неё опирается.

Страница обязана называть каждую переменную из образца `.env` compose-поставки и
давать каждый якорь, на который ссылаются сообщения программы
(`docs/deploy/compose.md#<якорь>`): по такой ссылке человек идёт, когда стек не
запустился. Якорь задаётся явно (`<a id="…"></a>`): правила якорей по русским
заголовкам у разных площадок свои.
"""

import argparse
import re
import sys
from pathlib import Path

PAGE = 'docs/deploy/compose.md'
ENV = 'docker/compose/templates/env.example'
# Где лежит то, что печатает сообщения с якорями.
SOURCES = ('crates/*/src', 'docker/compose', 'web/src')
SETTING = re.compile(r'^#?([A-Z][A-Z0-9_]*)=', re.MULTILINE)
LINK = re.compile(re.escape(PAGE) + r'#([A-Za-z0-9_-]+)')
ANCHOR = re.compile(r'<a id="([^"]+)"></a>')


def printed_anchors(root):
    """Якорь → первый файл, где на него ссылаются."""
    found = {}
    for pattern in SOURCES:
        for top in sorted(root.glob(pattern)):
            for path in sorted(top.rglob('*')):
                if not path.is_file():
                    continue
                text = path.read_text(encoding='utf-8', errors='ignore')
                for anchor in LINK.findall(text):
                    found.setdefault(anchor, path.relative_to(root).as_posix())
    return found


def problems(root):
    page_path = root / PAGE
    if not page_path.is_file():
        return [f'нет {PAGE}']
    page = page_path.read_text(encoding='utf-8')
    names = SETTING.findall((root / ENV).read_text(encoding='utf-8'))
    if not names:
        return [f'в {ENV} не нашлось ни одной переменной: проверять нечего, формат изменился']
    found = [
        f'{PAGE}: не названа переменная {name} из {ENV}'
        for name in dict.fromkeys(names)
        if not re.search(rf'(?<![A-Z0-9_]){name}(?![A-Z0-9_])', page)
    ]
    anchors = set(ANCHOR.findall(page))
    found += [
        f'{PAGE}: нет якоря #{anchor}, на него ссылается {source}'
        for anchor, source in printed_anchors(root).items()
        if anchor not in anchors
    ]
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--root', type=Path, default=Path(__file__).resolve().parents[2])
    found = problems(parser.parse_args().root)
    for line in found:
        print(line, file=sys.stderr)
    return 1 if found else 0


if __name__ == '__main__':
    sys.exit(main())
