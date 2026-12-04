# Проба разреза разговора на сообщении N

Прототип, не код продукта (задача плана №437). Выводы — в разделах «Разрез разговора на сообщении N» файлов `docs/stage0/{claude-code,codex,opencode,pi}.md`, доказательства — в `docs/stage0/evidence/fork_at/`.

Нужны Python 3 (только стандартная библиотека), установленные CLI и, для Pi, Node. Учётные записи не нужны и не читаются: каждый CLI получает временные `HOME`, XDG и свой каталог конфигурации, провайдер — `mock.py` на loopback, он же мёртвый прокси для всего остального.

```bash
python3 spikes/fork-probe/claude_probe.py
python3 spikes/fork-probe/codex_probe.py
python3 spikes/fork-probe/opencode_probe.py
python3 spikes/fork-probe/pi_probe.py
```

Каждый скрипт перезаписывает свой каталог доказательств и удаляет временный корень `/tmp/fp-<cli>.*`; `FP_KEEP=1` оставляет его вместе с полными телами запросов (`requests.jsonl`). Из установки Pi берётся только код пакета (`~/.pi/agent/install/`), другой путь задаёт `FP_PI_PACKAGE_DIR`.

`FAIL` и `ok: false` в доказательствах — часть результата (например, разрез, не переживший SIGKILL), а не сбой пробы.
