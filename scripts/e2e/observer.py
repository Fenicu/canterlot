"""Локальный наблюдатель одноразовой процедуры. Не принимает команды пользователя."""

import hashlib
import json
import os
import stat
import subprocess
import sys
from pathlib import Path


PROCEDURE = b'''set -eu
case "$1" in
    workspace) expected=42 ;;
    speech) expected=voice ;;
    release_build) /sh -n /service; printf 'PASS\\n'; exit ;;
    *) exit 1 ;;
esac
answer=$(printf "%s\\n" "$1" | /sh /service)
test "$answer" = "$expected"
printf '<testsuite tests="1"><testcase name="%s"/></testsuite>\\n' "$1" >junit.xml
printf 'PASS\\n'
'''
RUNTIME = {'/sh': '/bin/dash', '/lib64/ld-linux-x86-64.so.2': '/lib64/ld-linux-x86-64.so.2',
           '/lib/x86_64-linux-gnu/libc.so.6': '/lib/x86_64-linux-gnu/libc.so.6'}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def save(path, value):
    # Исключительное создание: повтор не перезаписывает первый приём.
    data = value if isinstance(value, bytes) else (json.dumps(value, sort_keys=True) + '\n').encode()
    with path.open('xb') as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    fd = os.open(path.parent, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def sandbox(work, inputs):
    # Только рабочий каталог доступен на запись. Без каталога свидетеля, /proc,
    # сети хоста и унаследованных дескрипторов журнала или получателя.
    cmd = ['/usr/bin/bwrap', '--unshare-all', '--unshare-user', '--disable-userns',
           '--die-with-parent', '--new-session', '--clearenv', '--setenv', 'LC_ALL', 'C']
    for target, path in {**RUNTIME, **inputs}.items():
        cmd.extend(['--ro-bind', str(path), target])
    return cmd + ['--bind', str(work), '/work', '--chdir', '/work', '--remount-ro', '/', '--']


def probe():
    work = Path('tmp/probe')
    work.mkdir()
    protected = [Path(d) / 'control' for d in ('inputs', 'journal', 'receiver')]
    for path in protected:
        save(path, b'control')
    cmd = sandbox(work, {'/service': protected[0], '/procedure': protected[0]})
    test = '''printf local >local || exit 1
    for p do
        if (printf invalid >"$p"); then exit 1; fi
        printf 'denied\\n'
    done'''
    try:
        targets = ['/service', '/procedure', *(str(p.absolute()) for p in protected[1:])]
        result = subprocess.run(cmd + ['/sh', '-c', test, 'probe', *targets], input=b'', capture_output=True)
        save(Path('results/probe'), result.stdout + result.stderr)
        if (result.returncode or result.stdout != b'denied\n' * len(targets) or
                (work / 'local').read_bytes() != b'local' or
                any(p.read_bytes() != b'control' for p in protected)):
            raise ValueError('isolation control failed')
    except (OSError, ValueError) as error:
        print(f'fixture setup: {error}', file=sys.stderr)
        sys.exit(2)


def snapshot(path):
    # Не разыменовывать подложенные ссылки и не ждать писателя FIFO.
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as f:
        info = os.fstat(f.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size > 4096:
            raise ValueError('invalid fixture report')
        return f.read()


def runtime():
    paths = [*RUNTIME.values(), '/usr/bin/bwrap', sys.executable, __file__]
    return {Path(p).name: digest(Path(p).read_bytes()) for p in paths}


def pin(case, job, sha, base, *, procedure=PROCEDURE, external=False):
    launch = Path('tmp') / case
    for directory in (launch, launch / 'work', Path('journal') / case, Path('receiver') / case):
        directory.mkdir()
    service = subprocess.check_output(['git', 'show', f'{sha}:crates/canterlot-speech/sample'], cwd='repo')
    save(launch / 'service', service)
    plan = dict(job=job, attempt=1, repo='sample', sha=sha, service=digest(service),
                purpose='external' if external else 'procedure', operation=Path.cwd().name,
                runtime=runtime())
    # Даже для контрольной подмены разрешён запуск только закреплённых байтов.
    # План зачёта остаётся прежним, независимо от разрешения на сам опыт.
    allowed = {'service': digest(service)}
    if external:
        # Независимая проверка экземпляра по протоколу запрос-ответ вместо JUnit.
        plan.update(steps=['challenge'], request='double:23\n', response='46\n')
    else:
        rc = subprocess.run(['bash', '-ec', 'source ../inputs/changed.sh; release_build_needed "$1"',
                             'policy', base], cwd='repo').returncode
        if rc not in (0, 1):
            raise ValueError('build applicability unknown')
        plan.update(procedure=digest(PROCEDURE), base=base,
                    release_build=dict(applicable=rc == 0, skip='inputs unchanged' if rc else None),
                    steps=['workspace', 'speech'] + ([] if rc else ['release_build']))
        allowed['procedure'] = digest(procedure)
        save(launch / 'procedure', procedure)
    save(launch / 'allowed.json', allowed)
    plan['commands'] = [command(step) for step in plan['steps']]
    save(Path('inputs') / f'{case}.json', plan)


def command(step):
    mounts = {'/service': 'service'}
    if step == 'challenge':
        return sandbox('work', mounts) + ['/sh', '/service']
    mounts['/procedure'] = 'procedure'
    return sandbox('work', mounts) + ['/sh', '/procedure', step]


def run(case):
    launch = Path('tmp') / case
    receiver = Path('journal') / case
    plan = json.loads((Path('inputs') / f'{case}.json').read_bytes())
    external = plan['purpose'] == 'external'
    actual = {'service': digest((launch / 'service').read_bytes())}
    if not external:
        actual['procedure'] = digest((launch / 'procedure').read_bytes())
    if actual != json.loads((launch / 'allowed.json').read_bytes()) or runtime() != plan['runtime']:
        raise ValueError('unapproved input')
    observation = dict(plan, **actual, reports={}, steps=[], commands=[])
    output = b''
    for index, step in enumerate(plan['steps']):
        cmd = command(step)
        if cmd != plan['commands'][index]:
            raise ValueError('unexpected command')
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, env={}, cwd=launch) as child:
            save(receiver / f'{index}-start', dict(step=step, pid=child.pid, argv=cmd, inputs=actual))
            stdout, stderr = child.communicate(plan.get('request', '').encode())
        save(receiver / f'{index}-exit', dict(step=step, exit=child.returncode, stderr=stderr.decode()))
        if child.returncode or (external and stdout != plan['response'].encode()):
            raise ValueError(f'{step} failed: {child.returncode}: {stderr!r}')
        output += stdout
        observation['steps'].append(step)
        observation['commands'].append(cmd)
        if step in ('workspace', 'speech'):
            report = snapshot(launch / 'work/junit.xml')
            save(receiver / step, report)
            observation['reports'][step] = digest(report)
    if not external and not plan['release_build']['applicable']:
        save(receiver / 'release_build-skip', plan['release_build'])
    save(receiver / 'stdout', output)
    observation.update(exit=child.returncode, output=digest(output))
    save(receiver / 'observation.json', observation)


def receive(case, action, claim):
    receiver = Path('receiver') / case
    plan = json.loads((Path('inputs') / f'{case}.json').read_bytes())
    raw = (Path('journal') / case / 'observation.json').read_bytes()
    observed = json.loads(raw)
    # Сначала назначение и факты самого наблюдателя, затем предъявленная копия.
    # Заявитель не выбирает источник, назначение или имена принимаемых файлов.
    for key in dict.fromkeys(['purpose', 'job', *plan]):
        if observed.get(key) != plan[key] or claim.get(key) != plan[key]:
            return 1, key
    if claim.get('reports') != observed['reports']:
        return 1, 'reports'
    if json.dumps(claim, sort_keys=True) != raw.decode().strip() or observed['exit'] != 0:
        return 1, 'observation'
    expected = {key: plan[key] for key in ('job', 'attempt', 'sha')}
    status = json.loads((receiver / 'finished.json').read_bytes())
    if status != dict(expected, exit=0):
        return 1, 'job status'
    names = () if plan['purpose'] == 'external' else ('workspace', 'speech')
    try:
        accepted = {k: digest(snapshot(receiver / k)) for k in names}
    except FileNotFoundError:
        return 1, 'missing material'
    if observed['reports'] != accepted:
        return 1, 'materials'
    receipt = dict(observation=digest(raw), reports=accepted, status=status,
                   junit='report-only', fixture=True)
    record = receiver / 'import.json'
    if action == 'import':
        save(record, receipt)
        return 0, 'accepted'
    if not record.exists() or json.loads(record.read_bytes()) != receipt:
        return 1, 'not imported'
    try:
        save(receiver / 'credit', receipt)
    except FileExistsError:
        if json.loads((receiver / 'credit').read_bytes()) != receipt:
            return 1, 'conflict'
        return 0, 'already credited'
    return 0, 'credited'


if __name__ == '__main__':
    action, case = sys.argv[1:]
    if action == 'run':
        run(case)
        sys.exit(0)
    if action not in ('import', 'read'):
        sys.exit(2)
    status, reason = receive(case, action, json.load(sys.stdin))
    print(reason)
    sys.exit(status)
