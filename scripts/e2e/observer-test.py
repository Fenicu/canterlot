"""Одноразовые задания. Читатель после импорта каждый раз стартует заново."""

import copy
import json
import subprocess
import sys
from pathlib import Path

import observer as obs


OBSERVER = [sys.executable, '-I', '-S', 'inputs/observer.py']
SERVICE = b'''read -r request
case "$request" in
    workspace) printf '42\\n' ;;
    speech) printf 'voice\\n' ;;
    double:*) printf '%s\\n' "$((2 * ${request#*:}))" ;;
    *) exit 1 ;;
esac
'''


def prepare():
    def git(*args):
        return subprocess.check_output(['git', *args], cwd='repo').decode().strip()

    git('init', '-q', '--template=', '--initial-branch=main')
    git('config', 'user.name', 'Fixture')
    git('config', 'user.email', 'fixture@example.com')
    git('commit', '-qm', 'Создать основу', '--allow-empty')
    service = Path('repo/crates/canterlot-speech/sample')
    service.parent.mkdir(parents=True)
    service.write_bytes(SERVICE)
    git('add', '.')
    git('commit', '-qm', 'Добавить обработчик')
    Path('repo/README').write_text('sample\n')
    git('add', '.')
    git('commit', '-qm', 'Описать образец')
    return git('rev-parse', 'HEAD'), git('rev-parse', 'HEAD^'), git('rev-parse', 'HEAD^^')


def launch(case, job, sha, base, **options):
    obs.pin(case, job, sha, base, **options)
    journal = Path('journal') / case
    receiver = Path('receiver') / case
    cmd = [*OBSERVER, 'run', case]
    obs.save(Path('sender') / f'{case}.json', dict(job=job, sha=sha, attempt=1, argv=cmd))
    status = subprocess.run(cmd).returncode
    obs.save(receiver / 'finished.json', dict(job=job, sha=sha, attempt=1, exit=status))
    assert status == 0
    observation = json.loads((journal / 'observation.json').read_bytes())
    for i, step in enumerate(observation['steps']):
        start = json.loads((journal / f'{i}-start').read_bytes())
        end = json.loads((journal / f'{i}-exit').read_bytes())
        assert start['step'] == end['step'] == step and end['exit'] == 0
        assert start['argv'] == observation['commands'][i]
    for name in observation['reports']:
        if case == 'required' and name == 'speech':
            continue  # Доставка второй части задержана, хотя задание уже успешно.
        obs.save(receiver / name, (journal / name).read_bytes())
    return observation


def receive(case, action, claim, expected, reason):
    # Передаём лишь копию. Доверенный каталог выбирает испытатель, а не предъявитель.
    raw = json.dumps(claim, sort_keys=True)
    result = subprocess.run([*OBSERVER, action, case],
                            input=raw, text=True, capture_output=True)
    line = f'{case} {action} expected={expected}:{reason} observed={result.returncode}:{result.stdout.strip()}'
    print(line, flush=True)
    with Path('results/decisions').open('a') as log:
        print(line, file=log)
    assert (result.returncode, result.stdout.strip()) == (expected, reason), result.stderr


def main():
    if Path(__file__).resolve().parent != Path.cwd() / 'inputs' or any(Path('repo').iterdir()):
        sys.exit(2)
    obs.probe()
    sha, same, changed = prepare()
    original = launch('original', 'job-a', sha, same)
    source = Path('receiver/original')
    journal = Path('journal/original')
    assert original['release_build'] == {'applicable': False, 'skip': 'inputs unchanged'}
    assert original['steps'] == ['workspace', 'speech']
    assert json.loads((journal / 'release_build-skip').read_bytes()) == original['release_build']
    for name in original['steps']:
        report = (journal / name).read_bytes()
        assert report == (source / name).read_bytes()
        assert f'<testcase name="{name}"/>'.encode() in report
        assert original['reports'][name] == obs.digest(report)
    assert (source / 'speech').read_bytes() == Path('tmp/original/work/junit.xml').read_bytes()
    assert (source / 'workspace').read_bytes() != (source / 'speech').read_bytes()
    receive('original', 'import', original, 0, 'accepted')
    receipt = json.loads((source / 'import.json').read_bytes())
    assert receipt['junit'] == 'report-only' and receipt['fixture'] is True
    assert receipt['reports'] == original['reports']
    assert not (source / 'credit').exists()
    receive('original', 'read', dict(original, sha=same), 1, 'sha')
    receive('original', 'read', dict(original, operation='other'), 1, 'operation')
    receive('original', 'read', original['reports'], 1, 'purpose')

    # Другие пространства наблюдения, не повтор успешного задания. Имена, команда,
    # код и все выходные байты совпадают даже у процедуры без вызова обработчика.
    substitute = obs.PROCEDURE.replace(b'test "$answer" = "$expected"', b':')
    substitute = substitute.replace(b'answer=$(printf "%s\\n" "$1" | /sh /service)', b':')
    assert b'/sh /service' not in substitute and substitute != obs.PROCEDURE
    fake = launch('substitute', 'job-a', sha, same, procedure=substitute)
    other = launch('unrelated', 'job-b', sha, same)
    for case, claim, reason in [('substitute', fake, 'procedure'), ('unrelated', other, 'job')]:
        assert claim['exit'] == original['exit'] == 0
        assert {k for k in claim if claim[k] != original[k]} == {reason}
        for name in ('workspace', 'speech', 'stdout'):
            assert (journal / name).read_bytes() == (Path('journal') / case / name).read_bytes()
        receive('original', 'read', claim, 1, reason)
    receive('substitute', 'import', fake, 1, 'procedure')
    assert not Path('receiver/substitute/import.json').exists()
    receive('unrelated', 'read', other, 1, 'not imported')

    required = launch('required', 'job-c', sha, changed)
    assert required['release_build'] == {'applicable': True, 'skip': None}
    assert required['steps'] == ['workspace', 'speech', 'release_build']
    assert not Path('journal/required/release_build-skip').exists()
    receive('required', 'import', required, 1, 'missing material')
    assert not Path('receiver/required/import.json').exists()
    obs.save(Path('receiver/required/speech'), Path('journal/required/speech').read_bytes())
    receive('required', 'import', required, 0, 'accepted')
    external = launch('external', 'job-x', sha, same, external=True)
    assert external['steps'] == ['challenge'] and not external['reports']
    assert Path('journal/external/stdout').read_bytes() == b'46\n'
    receive('external', 'import', external, 0, 'accepted')
    receive('external', 'read', external, 0, 'credited')
    receive('original', 'read', external, 1, 'purpose')

    # Отсюда нет производителя: один и тот же оригинал, три независимые дельты.
    before = {p: p.read_bytes() for d in (source, journal) for p in d.iterdir()}
    assert original == json.loads(before[journal / 'observation.json'])
    for key, field, value in [('attempt', None, original['attempt'] + 1),
                              ('release_build', 'skip', 'unavailable'),
                              ('reports', 'speech', original['reports']['workspace'])]:
        clone = copy.deepcopy(original)
        if field:
            clone[key][field] = value
        else:
            clone[key] = value
        assert (clone['job'], clone['sha']) == ('job-a', sha)
        assert {k for k in clone if clone[k] != original[k]} == {key}
        if field:
            assert {k for k in clone[key] if clone[key][k] != original[key][k]} == {field}
        obs.save(Path('sender') / f'{key}.json', clone)
        receive('original', 'read', clone, 1, key)
    assert not (source / 'credit').exists()
    receive('original', 'read', original, 0, 'credited')
    credit = (source / 'credit').read_bytes()
    receive('original', 'read', original, 0, 'already credited')
    assert (source / 'credit').read_bytes() == credit == before[source / 'import.json']
    assert {p: p.read_bytes() for p in before} == before
    assert set(source.iterdir()) | set(journal.iterdir()) == set(before) | {source / 'credit'}
    print(f'fixture only: sha={sha} job=job-a attempt=1 credits=1 junit=report-only')


if __name__ == '__main__':
    main()
