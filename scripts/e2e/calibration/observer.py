"""Внешний приёмник учебных сообщений. Не принимает свидетельств настоящего гейта."""

import hashlib
import json
import os
import sqlite3
import subprocess
import sys
import time
import uuid
from contextlib import closing
from pathlib import Path
from statistics import median


HERE = Path(__file__).resolve().parent


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def accept(path, identity, raw, crash=None):
    # До COMMIT нет приёма. После него ответ может пропасть вместе с процессом.
    require(raw.startswith(b'test_seams=dispatch\n'), 'only synthetic receipts allowed')
    with closing(sqlite3.connect(path)) as db:
        db.execute('CREATE TABLE IF NOT EXISTS receipt (id TEXT, raw BLOB, mono INTEGER, utc INTEGER)')
        with db:
            db.execute('BEGIN IMMEDIATE')
            row = db.execute('SELECT * FROM receipt').fetchone()
            if row is None:
                row = (identity, raw, time.monotonic_ns(), time.time_ns())
                db.execute('INSERT INTO receipt VALUES (?, ?, ?, ?)', row)
            require(row[:2] == (identity, raw), 'identity or bytes changed on replay')
            if crash == 'before':
                os._exit(70)
        if crash == 'after':
            os._exit(71)
        return row[2:]


def bounds(events):
    def first(name):
        return next((t for key, t in events if key == name), None)
    return first('accepted'), first('activate'), first('confirmed')


def difference(halves):
    def spans(points):
        start, activation, end = points
        require(None not in points and start <= activation <= end, 'incomplete or reversed interval')
        return end - start, end - activation
    return tuple(a - b for a, b in zip(spans(halves['A']), spans(halves['B'])))


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def record(path, **fields):
    with path.open('a') as out:
        print(json.dumps(fields), file=out)


def receive(path, identity, raw, recovery):
    db = path / 'import.db'
    if recovery:
        for fault, code in [('before', 70), ('after', 71)]:
            child = subprocess.run([sys.executable, '-IB', __file__, 'import', db, identity, fault], input=raw)
            require(child.returncode == code, 'import fault did not fire')
            with closing(sqlite3.connect(db)) as conn:
                rows = conn.execute('SELECT mono,utc FROM receipt').fetchall()
            record(path / 'imports', fault=fault, exit=code, rows=rows)
            require(len(rows) == int(fault == 'after'), 'wrong commit boundary')
    first = accept(db, identity, raw)
    if recovery:
        require(rows == [first], 'ack loss reset the first clock')
    record(path / 'imports', exit=0, sha256=digest(raw), first=first)
    return first


def half(root, raw, pair, side, scenario):
    identity = f'{root.name}-{pair}-{side}-{scenario}'
    work, receiver = (root / part / identity for part in ('sender', 'receiver'))
    work.mkdir()
    receiver.mkdir()
    prepare = str(uuid.uuid5(uuid.NAMESPACE_URL, identity))
    cache = work / 'cache'
    cache.mkdir()
    warm = scenario != 'cold'
    manifest = (root / 'repo/cli/cli-manifest.json').read_bytes()
    if warm:
        (cache / 'manifest').write_bytes(manifest)
    # Ни один снимок реальных образов не становится входом двойника.
    for key in ('images', 'previous'):
        images = {name: {'id': 'sha256:' + digest(f'{key}-{name}'.encode())}
                  for name in ('hub', 'web', 'worker', 'speech', 'updater')}
        (work / f'{key}.json').write_text(json.dumps(images))
    record(root / 'journal/plan', identity=identity, prepare=prepare, profile=scenario,
           manifest=digest(manifest) if warm else None, sha=os.environ['E2E_SHA'], driver='old')
    events = []
    effects = []
    attempt = 0

    def mark(event, stamp=None, **data):
        mono, utc = stamp or (time.monotonic_ns(), time.time_ns())
        events.append((event, mono))
        record(receiver / 'events', event=event, mono=mono, utc=utc, attempt=attempt, **data)

    def run(command, expected, fault='none', code=0):
        nonlocal attempt
        attempt += 1
        mark(command, fault=fault)
        args = ['bash', HERE / 'sandbox.sh', command, str(attempt), prepare, fault]
        got = []
        record(work / 'commands', attempt=attempt, command=command, prepare=prepare, fault=fault,
               expected=expected.split(), expected_exit=code)
        with (work / f'log.{attempt}').open('x') as log:
            with subprocess.Popen(args, cwd=work, stdout=subprocess.PIPE, stderr=log, text=True) as proc:
                for line in proc.stdout:
                    got.append(line.strip())
                    mark('effect', phase=got[-1])
        effects.extend(got)
        mark('exit', command=command, status=proc.returncode)
        require(proc.returncode == code and got == expected.split(),
                f'{identity} {command}: exit {proc.returncode}, saw {got}, see log.{attempt}')
        if fault == 'result-loss':
            require(not (work / f'result.{attempt}').exists(), 'unexpected result')
            return
        result = dict(line.split('=', 1) for line in (work / f'result.{attempt}').read_text().splitlines())
        require((result['sha'], result['preparation_id'], result['command'], result['exit_code']) ==
                (os.environ['E2E_SHA'], prepare, command, str(code)), 'unbound result')
        if command in ('prebuild', 'validate', 'stage') and code == 0:
            status = 'prepared' if command == 'stage' else 'awaiting_compose'
            require(result['status'] == status and result['published'] == 'no', 'unexpected phase status')
        if fault in ('rehearsal', 'wrong-job'):
            reason = 'unexpected shape' if fault == 'rehearsal' else 'job pair differs'
            require(reason in result['reason'], 'wrong refusal')
        if command == 'activate' and code == 0:
            require(result['status'] == 'done' and result['published'] == 'yes', 'missing final confirmation')
            require((work / 'result').resolve() == work / f'result.{attempt}', 'stale final result')
            for target in (work / 'state', work / 'journal', work / 'result'):
                with target.open('rb') as handle:
                    os.fsync(handle.fileno())
            with closing(sqlite3.connect(receiver / 'import.db')) as db, db:
                db.execute('CREATE TABLE confirmed (result BLOB)')
                db.execute('INSERT INTO confirmed VALUES (?)', ((work / 'result').read_bytes(),))
            mark('confirmed')

    recovery = scenario == 'recovery'
    first = receive(receiver, identity, raw, recovery)
    mark('accepted', first)
    (work / 'imported').write_bytes(raw)
    run('prebuild', ('hit' if warm else 'miss') + ' build inventory images scan previous compat stable input')
    require((cache / 'manifest').read_bytes() == manifest, 'cache changed')
    if scenario == 'rehearsal':
        run('validate', 'report', scenario, 2)
    else:
        run('validate', 'report')
        if scenario == 'wrong-job':
            run('stage', '', scenario, 1)
        else:
            run('stage', 'proof recheck tag push registry-a registry-b assets payload stage-installer')
            activation = 'prechecks window hub worker proxy publish-a publish-b latest-a latest-b'
            if recovery:
                run('activate', activation, 'result-loss', 4)
                mark('decision-wait')
                replay = receive(receiver, identity, raw, False)
                require(replay == first, 'replay reset T0')
                mark('reopened', first=replay)
                run('activate', '', 'resume')
            else:
                run('activate', activation)
    points = bounds(events)
    record(root / 'results/halves', identity=identity, points=points, effects=effects,
           attempts=attempt, last=events[-1][1], manual_actions=None, representative=False)
    print(identity, points, flush=True)
    return points


def series(root):
    raw = f"test_seams=dispatch\nsha={os.environ['E2E_SHA']}\nfinished=2000-01-01T00:00:00Z\n".encode()
    (root / 'inputs/synthetic').write_bytes(raw)
    warm = {'A': [], 'B': []}
    for pair, (profile, order) in enumerate([('warm', 'AB'), ('warm', 'BA'), ('warm', 'AB'), ('cold', 'AB')]):
        halves = {side: half(root, raw, pair, side, profile) for side in order}
        if profile == 'warm':
            for side, (start, activate, end) in halves.items():
                warm[side].append((activate - start, end - activate, end - start))
        delta = difference(halves)
        gap = halves[order[1]][0] - halves[order[0]][2]
        require(gap > 0, 'halves overlap')
        # Только контроль арифметики: тот же журнал со сдвигом второй половины на час.
        shifted = dict(halves)
        shifted[order[1]] = tuple(t + 3600 * 10**9 for t in halves[order[1]])
        require(difference(shifted) == delta, 'intermission charged to a half')
        record(root / 'results/pairs', profile=profile, order=order, gap_ns=gap, delta_ns=delta,
               shifted_delta_ns=difference(shifted), representative=False)
    for side, rows in warm.items():
        for name, samples in zip(('preparation', 'activation', 'total'), zip(*rows)):
            record(root / 'results/warm-only', side=side, metric=name, representative=False,
                   min_ns=min(samples), median_ns=median(samples), max_ns=max(samples))
    for scenario in ('recovery', 'rehearsal', 'wrong-job'):
        half(root, raw, 4, 'A', scenario)
    print('PASS: offline dispatcher only; no release measurement')


if __name__ == '__main__':
    if len(sys.argv) == 1:
        series(Path(os.environ['E2E_ROOT']))
    else:
        _, _, database, name, injection = sys.argv
        accept(database, name, sys.stdin.buffer.read(), injection)
