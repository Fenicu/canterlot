"""Проверка наблюдателя, не установки. Получатель живёт вне процесса измерения."""

import json
from pathlib import Path
import socket
import subprocess
import sys
import unittest
from contextlib import ExitStack

from availability import union_ns


ROOT = Path(sys.argv.pop(1))
SHA = '0' * 40
SECOND = 1_000_000_000
SIGNALS = ('page', 'api', 'write', 'worker')


def trace(name, **patterns):
    """Время запроса можно сдвинуть на наносекунду, не меняя номер такта."""
    path = ROOT / 'sender' / name
    count = max(map(len, patterns.values()), default=6)
    with path.open('x') as out:
        print(json.dumps(dict(sha=SHA, half=name, slots=count, origin_ns=0)), file=out)
        for slot in range(count):
            row = {}
            for signal in SIGNALS:
                char = patterns.get(signal, '').ljust(count, '+')[slot]
                if char == '?':
                    continue
                mono = slot * SECOND + int(char == '>')
                row[signal] = dict(start_ns=mono, end_ns=mono + 5, utc_ns=mono + 123,
                                   result='down' if char == '-' else 'ok')
            print(json.dumps(dict(slot=slot, samples=row)), file=out)
    return path


class AvailabilityTest(unittest.TestCase):
    def report(self, *files, expected=0):
        command = 'report' if len(files) == 1 else 'compare'
        proc = subprocess.run(['bash', 'scripts/e2e/x1-availability.sh', command, *files],
                              stdout=subprocess.PIPE, check=False)
        (ROOT / 'results' / files[-1].name).write_bytes(proc.stdout)
        self.assertEqual(proc.returncode, expected, proc.stdout)
        return json.loads(proc.stdout)

    def test_healthy_then_wall_clock_step(self):
        healthy = self.report(trace('healthy'))
        self.assertTrue(healthy['complete'])
        for signal in SIGNALS:
            self.assertEqual(healthy['signals'][signal]['upper_ns'], 0)
        reference = self.report(trace('reference', write='+-+++'))
        stepped = trace('stepped', write='+-+++')
        rows = list(map(json.loads, stepped.read_text().splitlines()))
        for row in rows[3:]:
            for sample in row['samples'].values():
                sample['utc_ns'] += 60 * SECOND
        stepped.write_text(''.join(json.dumps(row) + '\n' for row in rows))
        report = self.report(stepped, expected=2)
        self.assertFalse(report['complete'])
        self.assertEqual(report['signals'], reference['signals'])
        self.assertEqual(len(report['clock_jumps']), 4)

    def test_interrupted_recovery_and_distinct_outages(self):
        signals = self.report(trace('recovery', api='++-++--+++-+++', write='++-+++'))['signals']
        self.assertEqual(signals['api']['events_ns'], [
            dict(a=SECOND, b=2 * SECOND, c=6 * SECOND, d=7 * SECOND,
                 lower=4 * SECOND, upper=6 * SECOND),
            dict(a=9 * SECOND, b=10 * SECOND, c=10 * SECOND, d=11 * SECOND,
                 lower=0, upper=2 * SECOND),
        ])
        self.assertEqual(signals['api']['upper_ns'], 8 * SECOND)
        self.assertEqual(signals['api']['lower_ns'], 4 * SECOND)
        self.assertEqual(signals['write']['upper_ns'], 2 * SECOND)
        self.assertEqual(signals['worker']['upper_ns'], 0)
        self.assertEqual(union_ns([(9, 12), (1, 5), (2, 4), (3, 7)]), 9)

    def test_unknown_is_not_zero(self):
        for name, pattern in [('open', '+-++'), ('left', '-+++'), ('gap', '+-+?+++')]:
            report = self.report(trace(name, api=pattern), expected=2)
            api = report['signals']['api']
            self.assertIsNone(api['upper_ns'])
            self.assertIsNone(api['lower_ns'])
            self.assertEqual(report['signals']['page']['upper_ns'], 0)
            if name == 'gap':
                self.assertEqual(api['missing'], [3])
                self.assertIsNone(api['events_ns'][0]['d'])
        base = trace('base')
        short = trace('truncated')
        short.write_bytes(short.read_bytes().rsplit(b'\n', 2)[0] + b'\n')
        pair = self.report(base, short, expected=2)
        self.assertIsNone(pair['delta_ns']['write'])
        self.assertIsNone(pair['within_limit']['api'])

    def test_pair_limit_without_rounding_or_compensation(self):
        control = trace('control', api='+-+++', write='+-+++')
        for signal in ('api', 'write'):
            other = 'api' if signal == 'write' else 'write'
            for jitter in (0, 1):
                pattern = '+---' + ('>' if jitter else '+') + '++'
                trial = trace(f'{signal}-{jitter}', **{signal: pattern})
                pair = self.report(control, trial, expected=jitter)
                self.assertEqual(pair['delta_ns'][signal], 2 * SECOND + jitter)
                self.assertEqual(pair['delta_ns'][other], -2 * SECOND)
                self.assertEqual(pair['within_limit'], {signal: not jitter, other: True})

    def test_reject_shared_channel_before_probing(self):
        raw = ROOT / 'sender' / 'invalid'
        local, peer = socket.socketpair(type=socket.SOCK_SEQPACKET)
        with local, peer:
            fd = local.fileno()
            cmd = ['bash', 'scripts/e2e/x1-availability.sh', 'sample', SHA, 'invalid', '3', raw,
                   *([str(fd)] * 4)]
            proc = subprocess.run(cmd, pass_fds=(fd,), capture_output=True)
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertFalse(raw.exists())
            with self.assertRaises(BlockingIOError):
                peer.recv(256, socket.MSG_DONTWAIT)

    def test_real_ticks_and_lost_write_reply(self):
        raw = ROOT / 'sender' / 'live-fixture'
        with ExitStack() as stack:
            receivers, fds = {}, []
            for signal in SIGNALS:
                local, peer = socket.socketpair(type=socket.SOCK_SEQPACKET)
                receivers[signal] = stack.enter_context(peer)
                peer.settimeout(5)
                fds.append(stack.enter_context(local).fileno())
            cmd = ['bash', 'scripts/e2e/x1-availability.sh', 'sample', SHA, 'fixture', '6', raw,
                   *map(str, fds)]
            output = stack.enter_context((ROOT / 'results' / 'sample').open('x'))
            child = stack.enter_context(subprocess.Popen(cmd, pass_fds=fds, stdout=output))
            accepted = []
            with (ROOT / 'receiver' / 'requests').open('x') as log:
                for slot in range(6):
                    # Барьер: последовательный опрос не сможет получить даже первый ответ.
                    requests = {s: peer.recv(256) for s, peer in receivers.items()}
                    for signal, request in requests.items():
                        self.assertEqual(request, f'{SHA} fixture {signal} {slot}'.encode())
                        result = ({'page': 'maintenance', 'api': 'down', 'write': 'denied',
                                   'worker': 'not_ready'}[signal] if slot == 1 else 'ok')
                        print(request.decode(), result, file=log, flush=True)
                        if signal == 'write' and result == 'ok':
                            accepted.append(slot)
                            if slot == 2:
                                late = request + b' ok'  # Запись принята, ответ потерян в этом такте.
                                continue
                            if slot == 3:
                                receivers[signal].sendall(late)
                        receivers[signal].sendall(request + b' ' + result.encode())
            self.assertEqual(child.wait(timeout=5), 2)
        self.assertEqual(accepted, [0, 2, 3, 4, 5])
        header, *rows = map(json.loads, raw.read_text().splitlines())
        self.assertEqual(len(rows), 6)
        for slot, row in enumerate(rows):
            for sample in row['samples'].values():
                due = header['origin_ns'] + slot * SECOND
                self.assertLessEqual(due, sample['start_ns'])
                self.assertLessEqual(sample['start_ns'], sample['end_ns'])
                self.assertLess(sample['start_ns'], due + SECOND)
        self.assertEqual([rows[0]['samples'][s]['result'] for s in SIGNALS], ['ok'] * 4)
        self.assertEqual(rows[2]['samples']['write']['result'], 'timeout')
        self.assertEqual(rows[3]['samples']['write']['unmatched'], 1)
        self.assertEqual(rows[1]['samples']['page']['result'], 'maintenance')
        self.assertEqual(rows[1]['samples']['write']['result'], 'denied')
        report = self.report(raw, expected=2)['signals']
        self.assertEqual(report['write']['missing'], [2])
        self.assertIsNone(report['write']['upper_ns'])
        for signal in ('api', 'page', 'worker'):
            self.assertEqual(report[signal]['events_ns'][0]['d'], rows[2]['samples'][signal]['start_ns'])


if __name__ == '__main__':
    unittest.main(verbosity=2)
