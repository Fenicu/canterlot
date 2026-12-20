"""Независимые пробы доступности только в изолированной лаборатории."""

import argparse
import json
import os
from pathlib import Path
import re
import select
import socket
import sys
import time
from contextlib import ExitStack


SECOND = 1_000_000_000
SIGNALS = ('page', 'api', 'write', 'worker')
FAILURES = {'page': 'maintenance', 'api': 'not_ready', 'write': 'denied', 'worker': 'not_ready'}


def union_ns(intervals):
    total = 0
    end = None
    for left, right in sorted(intervals):
        if end is None or left > end:
            end = left
        if right > end:
            total += right - end
            end = right
    return total


def outages(points):
    events, missing = [], []
    a = b = c = d = None
    streak = 0

    def close():
        events.append(dict(a=a, b=b, c=c, d=d, lower=c - b,
                           upper=None if a is None or d is None else d - a))

    for slot, (stamp, result) in enumerate(points):
        if result is None:
            missing.append(slot)
            d = None
            if b is not None:
                close()
            a = b = c = None
            streak = 0
        elif result == 'ok':
            if streak == 0:
                d = stamp
            streak += 1
            if b is not None and streak == 3:
                close()
                b = c = None
            if b is None:
                a = stamp
        else:
            if b is None:
                b = stamp
            c = stamp
            streak = 0
    if b is not None:
        d = None
        close()
    known = not missing and streak >= 3 and all(e['upper'] is not None for e in events)
    return dict(events_ns=events, missing=missing,
                lower_ns=union_ns((e['b'], e['c']) for e in events) if known else None,
                upper_ns=union_ns((e['a'], e['d']) for e in events) if known else None)


def validate(sha, half, slots, origin_ns):
    if not re.fullmatch('[a-f0-9]{40}', sha) or not re.fullmatch(r'[\w.-]{1,80}', half, re.ASCII):
        raise ValueError('expected full SHA and a lab half identifier')
    if type(slots) is not int or slots < 3 or type(origin_ns) is not int:
        raise ValueError('expected at least three slots and a monotonic origin')


def report(path):
    with path.open() as src:
        header = json.loads(src.readline())
        validate(**header)
        rows = {}
        last = -1
        for line in src:
            row = json.loads(line)
            slot = row['slot']
            if type(slot) is not int or not last < slot < header['slots']:
                raise ValueError('invalid slot')
            rows[slot] = row['samples']
            last = slot

    jumps = []
    signals = {}
    for signal in SIGNALS:
        points = []
        offset = None
        for slot in range(header['slots']):
            sample = rows.get(slot, {}).get(signal, {})
            due = header['origin_ns'] + slot * SECOND
            stamp, end = sample.get('start_ns'), sample.get('end_ns')
            utc, result = sample.get('utc_ns'), sample.get('result')
            if (not all(type(t) is int for t in (stamp, end, utc))
                    or not due <= stamp <= end < due + SECOND
                    or result not in ('ok', 'down', FAILURES[signal])):
                result = None
            else:
                if offset is not None and abs(utc - stamp - offset) >= SECOND:
                    jumps.append(dict(signal=signal, slot=slot))
                offset = utc - stamp
            points.append((stamp, result))
        signals[signal] = outages(points)
    complete = not jumps and all(s['upper_ns'] is not None for s in signals.values())
    return dict(**header, signals=signals, clock_jumps=jumps, complete=complete)


def compare(control, trial):
    if control['sha'] != trial['sha'] or control['half'] == trial['half']:
        raise ValueError('expected different halves for the same SHA')
    delta = {}
    for signal in SIGNALS:
        a, b = (half['signals'][signal]['upper_ns'] for half in (control, trial))
        delta[signal] = None if a is None or b is None else b - a
    limits = {s: None if delta[s] is None else delta[s] <= 2 * SECOND for s in ('api', 'write')}
    return dict(control=control, trial=trial, delta_ns=delta, within_limit=limits,
                complete=control['complete'] and trial['complete'])


def probe(channels, header, slot, due):
    # Один срок на четыре пробы. Задержавшийся получатель не сдвигает следующий такт.
    deadline = due + 900_000_000
    samples, pending = {}, {}
    for signal, channel in channels.items():
        key = f"{header['sha']} {header['half']} {signal} {slot}".encode()
        sample = samples[signal] = dict(start_ns=time.monotonic_ns(), utc_ns=time.time_ns(),
                                        result='missed')
        if sample['start_ns'] >= deadline:
            continue
        try:
            channel.send(key)
            pending[channel] = (key, sample)
            sample['result'] = 'timeout'
        except OSError:
            sample.update(result='channel_error', end_ns=time.monotonic_ns())
    while pending:
        left = deadline - time.monotonic_ns()
        if left <= 0:
            break
        ready, _, _ = select.select(list(pending), [], [], left / SECOND)
        for channel in ready:
            key, sample = pending[channel]
            try:
                packet = channel.recv(256)
            except OSError:
                packet = b''
            now = time.monotonic_ns()
            if now >= deadline:
                break
            if not packet:
                sample.update(result='channel_error', end_ns=now)
            else:
                tag, _, result = packet.rpartition(b' ')
                if tag != key:
                    # Запоздавший ответ не подтверждает следующую запись.
                    sample['unmatched'] = sample.get('unmatched', 0) + 1
                    continue
                if result not in (b'ok', b'down', b'maintenance', b'not_ready', b'denied'):
                    result = b'unknown'
                sample.update(result=result.decode(), end_ns=now)
            del pending[channel]
    for _, sample in pending.values():
        sample['end_ns'] = time.monotonic_ns()
    return samples


def capture(args):
    validate(args.sha, args.half, args.slots, 0)
    # Дублированный дескриптор мог бы доставить чужую пробу приёмнику записи.
    if len({os.fstat(fd).st_ino for fd in args.fds}) != len(SIGNALS):
        raise ValueError('expected four independent lab channels')
    with ExitStack() as stack:
        channels = {}
        for signal, fd in zip(SIGNALS, args.fds):
            channel = stack.enter_context(socket.socket(fileno=fd))
            if (channel.family != socket.AF_UNIX or channel.type != socket.SOCK_SEQPACKET
                    or channel.getpeername() or channel.getsockname()):
                raise ValueError('expected unnamed local socket pairs')
            channel.setblocking(False)
            channels[signal] = channel
        out = stack.enter_context(args.path.open('x', buffering=1))
        origin = time.monotonic_ns()
        header = dict(sha=args.sha, half=args.half, slots=args.slots, origin_ns=origin)
        print(json.dumps(header), file=out)
        for slot in range(args.slots):
            due = origin + slot * SECOND
            left = due - time.monotonic_ns()
            if left > 0:
                select.select([], [], [], left / SECOND)
            samples = probe(channels, header, slot, due)
            print(json.dumps(dict(slot=slot, samples=samples)), file=out)
    return report(args.path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    sample = commands.add_parser('sample')
    sample.add_argument('sha')
    sample.add_argument('half')
    sample.add_argument('slots', type=int)
    sample.add_argument('path', type=Path)
    sample.add_argument('fds', nargs=4, type=int, help='lab sockets: page api write worker')
    commands.add_parser('report').add_argument('path', type=Path)
    pair = commands.add_parser('compare')
    pair.add_argument('control', type=Path)
    pair.add_argument('trial', type=Path)
    args = parser.parse_args()
    try:
        if args.command == 'sample':
            result = capture(args)
        elif args.command == 'report':
            result = report(args.path)
        else:
            result = compare(report(args.control), report(args.trial))
    except (OSError, ValueError, TypeError, KeyError, AttributeError) as error:
        parser.error(str(error))
    print(json.dumps(result))
    if not result['complete']:
        return 2
    return 0 if all(result.get('within_limit', {}).values()) else 1


if __name__ == '__main__':
    sys.exit(main())
