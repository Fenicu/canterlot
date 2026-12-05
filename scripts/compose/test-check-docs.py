#!/usr/bin/env python3
"""Самотесты проверки docs/deploy/compose.md: гоняют скрипт по временным деревьям."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name('check-docs.py')

ENV = """# Образец. Пример строки COMPOSE_FILE без присваивания не переменная.
#   CANTERLOT_NOT_A_SETTING=1 внутри пояснения
#COMPOSE_PROJECT_NAME=canterlot-aio
#CANTERLOT_UID=1000
CANTERLOT_ORIGIN=http://localhost:8480
"""
PAGE = """# Установка

`COMPOSE_PROJECT_NAME`, `CANTERLOT_UID`, `CANTERLOT_ORIGIN`.

<a id="restore"></a>
## Восстановление
"""
CODE = 'const HINT: &str = "see docs/deploy/compose.md#restore";\n'


def run(page=PAGE, env=ENV, code=CODE):
    files = {
        'docker/compose/templates/env.example': env,
        'crates/canterlot-hub/src/main.rs': code,
    }
    if page is not None:
        files['docs/deploy/compose.md'] = page
    with tempfile.TemporaryDirectory() as tmp:
        for rel, text in files.items():
            path = Path(tmp) / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding='utf-8')
        return subprocess.run(
            [sys.executable, str(SCRIPT), '--root', tmp],
            capture_output=True, text=True, env={'PATH': '/usr/bin:/bin'},
        )


class CheckDocs(unittest.TestCase):
    def test_complete_page_passes(self):
        result = run()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_missing_variable_is_named(self):
        result = run(page=PAGE.replace('`CANTERLOT_UID`, ', ''))
        self.assertEqual(result.returncode, 1)
        self.assertIn('CANTERLOT_UID', result.stderr)
        self.assertNotIn('CANTERLOT_ORIGIN', result.stderr)

    def test_longer_name_does_not_count_as_mention(self):
        result = run(page=PAGE.replace('`CANTERLOT_UID`', '`CANTERLOT_UID_OLD`'))
        self.assertEqual(result.returncode, 1)
        self.assertIn('CANTERLOT_UID', result.stderr)

    def test_anchor_printed_by_code_must_resolve(self):
        result = run(code=CODE + '// docs/deploy/compose.md#second-stack\n')
        self.assertEqual(result.returncode, 1)
        self.assertIn('#second-stack', result.stderr)
        self.assertIn('crates/canterlot-hub/src/main.rs', result.stderr)

    def test_missing_page_fails(self):
        result = run(page=None)
        self.assertEqual(result.returncode, 1)
        self.assertIn('docs/deploy/compose.md', result.stderr)

    def test_env_without_variables_fails(self):
        result = run(env='# пусто\n')
        self.assertEqual(result.returncode, 1)
        self.assertIn('env.example', result.stderr)


if __name__ == '__main__':
    unittest.main()
