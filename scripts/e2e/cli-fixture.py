"""Только из cli-fixture.sh, в отдельном сетевом пространстве имён."""

import base64
import hashlib
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from pathlib import Path

import stub


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def record(event, **fields):
    with stub.LOCK:
        print(json.dumps(dict(event=event, **fields)), flush=True)


def message_id(number):
    return f'msg_{number:032x}'


class Model(stub.Handler):
    def do_GET(self):
        root = Path(os.environ['E2E_ROOT'])
        if self.path == '/control/cli/' + root.name:
            (root / 'receiver/control').write_text('GET ' + self.path + '\n')
            self.send_response(204)
            self.end_headers()
        elif self.path in ('/tool/1', '/tool/2'):
            record('tool.start', path=self.path)
            self.server.tools.append(self.path)
            if self.path == '/tool/1':
                self.server.blocked.set()
                require(self.server.release.wait(220), 'tool barrier expired')
            self.reply_json(200, {'completed': self.path})
            record('tool.reply', path=self.path)
        else:
            self.reply_json(404, {})

    def answer(self, path, body):
        require(path == '/v1/chat/completions' and body['model'] == 'test', 'unexpected route')
        messages = body['messages']
        users = [m['content'] for m in messages if m['role'] == 'user']
        if not body.get('tools'):
            record('auxiliary', path=path)
            return super().answer(path, body)
        latest = users[-1]
        results = [m['content'] for m in messages if m['role'] == 'tool']
        record('provider', path=path, users=users, results=results)
        self.server.requests.append((users, results))
        if latest == 'msg-STOP':
            self.server.stopping.set()
            require(self.server.stopped.wait(20), 'interrupt barrier expired')
            return
        if latest != 'msg-TOOLS' or results:
            return super().answer(path, body)
        # Два независимых действия в одном шаге. Команды неизменны, не из ввода CLI.
        self.send_response(200)
        self.send_header('content-type', 'text/event-stream')
        self.send_header('connection', 'close')
        self.end_headers()
        calls = []
        for i in (1, 2):
            command = f'curl -q -fsS http://127.0.0.1:{self.server.server_port}/tool/{i}'
            args = json.dumps({'command': command, 'timeout': 240000})
            calls.append({'index': i - 1, 'id': f'call_{i}', 'type': 'function',
                          'function': {'name': 'shell', 'arguments': args}})
        for delta, reason in [({'role': 'assistant'}, None), ({'tool_calls': calls}, None), ({}, 'tool_calls')]:
            self.event({'id': 'chatcmpl-tools', 'object': 'chat.completion.chunk', 'created': 1,
                        'model': 'test', 'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]})
        self.wfile.write(b'data: [DONE]\n\n')


def provider():
    server = stub.ThreadingHTTPServer(('127.0.0.1', 0), Model)
    server.requests, server.tools = [], []
    server.stopping, server.stopped = threading.Event(), threading.Event()
    server.blocked, server.release = threading.Event(), threading.Event()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f'http://127.0.0.1:{server.server_port}'
    subprocess.run(['bash', '-ec', 'source /fixture.sh; fixture_probe "$1"', 'probe', str(server.server_port)], check=True)
    model = {'name': 'test', 'capabilities': {'tools': True}, 'limit': {'context': 200000, 'output': 8192}}
    fake = {'name': 'Fake', 'package': '@ai-sdk/openai-compatible', 'models': {'test': model},
            'settings': {'baseURL': base + '/v1', 'apiKey': 'dummy'}}
    config = Path('/profile/.config/opencode/opencode.json')
    config.parent.mkdir(parents=True)
    config.write_text(json.dumps({'model': 'fake/test', 'providers': {'fake': fake},
                                  'update': 'disable', 'share': 'disabled'}))
    return server


class Receiver:
    def __init__(self, process, password):
        self.base = json.loads(process.stdout.readline())['url']
        addr = urllib.parse.urlsplit(self.base)
        require(addr.scheme == 'http' and addr.hostname == '127.0.0.1' and addr.port, 'unexpected endpoint')
        self.headers = {'Content-Type': 'application/json', 'Authorization': 'Basic ' +
                        base64.b64encode(('opencode:' + password).encode()).decode()}
        self.sid = self.call('/session', {'title': 'fixture'})['id']
        self.session = '/session/' + self.sid
        self.events = self.open('/event')

    def open(self, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        return urllib.request.urlopen(urllib.request.Request(self.base + '/api' + path, data, self.headers), timeout=210)

    def call(self, path, body=None):
        with self.open(path, body) as response:
            return json.load(response)['data']

    def submit(self, n, text, delivery='queue'):
        mid = message_id(n)
        record('submit', id=mid, text=text, session=self.sid, delivery=delivery)
        reply = self.call(self.session + '/prompt', {'id': mid, 'text': text, 'delivery': delivery})
        record('receipt', id=reply['id'], session=reply['sessionID'])
        require(reply['id'] == mid and reply['sessionID'] == self.sid, 'receipt mismatch')

    def until(self, kind, n=None):
        for line in self.events:
            if not line.startswith(b'data: '):
                continue
            event = json.loads(line[6:])
            data = event.get('data', {})
            if data.get('sessionID') != self.sid:
                continue
            name = event['type']
            if name.startswith(('session.execution.', 'session.inbox.')):
                record(name, session=self.sid, seq=event['durable']['seq'], inbox=data.get('inboxID'))
            if name == 'session.' + kind:
                require(n is None or data['inboxID'] == message_id(n), 'unexpected delivery')
                return
            if name.startswith('session.execution.') or name == 'session.inbox.delivered':
                raise RuntimeError('unexpected boundary: ' + name)
        raise RuntimeError('lost event stream')

    def history(self):
        rows = self.call(self.session + '/message')
        users = [(r['id'], r['text']) for r in reversed(rows) if r['type'] == 'user']
        pending = [m['id'] for m in self.call(self.session + '/inbox')]
        active = self.sid in self.call('/session/active')
        record('history', session=self.sid, users=users, pending=pending, active=active,
               outcomes=[r['outcome'] for r in reversed(rows) if r['type'] == 'idle'])
        return users, pending, active

    def ordinary(self, n, text):
        self.submit(n, text)
        self.until('execution.started')
        self.until('inbox.delivered', n)
        self.until('execution.succeeded')
        users, pending, active = self.history()
        require(not pending and not active and users[-1] == (message_id(n), text), 'not settled')
        return users


def observe(cli, server, mode):
    before = cli.ordinary(1, 'msg-ONE')
    cli.submit(2, 'msg-STOP')
    cli.until('execution.started')
    cli.until('inbox.delivered', 2)
    require(server.stopping.wait(10), 'model not reached')
    with cli.open(cli.session + '/interrupt', {}) as reply:
        record('interrupt', status=reply.status)
    cli.until('execution.interrupted')
    server.stopped.set()
    interrupted, pending, active = cli.history()
    require(not pending and not active and interrupted == before + [(message_id(2), 'msg-STOP')], 'stop mismatch')
    cli.events.close()
    cli.events = cli.open('/event')
    require(cli.history() == (interrupted, [], False), 'history changed on reconnect')
    record('reconnected', channel='SSE')
    users = cli.ordinary(3, 'msg-THREE')
    require([u[-1] for u, _ in server.requests] == ['msg-ONE', 'msg-STOP', 'msg-THREE'], 'wrong model history')
    require(users == interrupted + [(message_id(3), 'msg-THREE')], 'unexpected control history')
    expected = interrupted + [(message_id(4 if mode == 'wrong-id' else 3), 'msg-THREE')]
    if users != expected:
        record('mismatch', expected=expected, observed=users)
        return 41
    if mode in ('queue', 'manual', 'long'):
        tool_step(cli, server, mode, users)
    return 0


def check_tools(server):
    paths = ['/tool/1', '/tool/2']
    require(sorted(server.tools) == paths, 'wrong tool count')
    for _, results in server.requests[4:]:
        require(sorted(json.loads(r)['completed'] for r in results) == paths, 'missing tool completion')


def tool_step(cli, server, mode, users):
    cli.submit(4, 'msg-TOOLS')
    cli.until('execution.started')
    cli.until('inbox.delivered', 4)
    require(server.blocked.wait(10), 'tool not reached')
    held = users + [(message_id(4), 'msg-TOOLS')]
    if mode == 'manual':
        cli.submit(5, 'msg-MANUAL', 'steer')
        cli.until('inbox.enqueued', 5)
        require(cli.history() == (held, [message_id(5)], True), 'manual input not pending')
        server.release.set()
        cli.until('inbox.delivered', 5)
        cli.until('execution.succeeded')
        require(cli.history() == (held + [(message_id(5), 'msg-MANUAL')], [], False), 'wrong manual history')
        require(len(server.requests) == 5 and server.requests[-1][0][-1] == 'msg-MANUAL', 'wrong manual step')
        check_tools(server)
        return
    if mode == 'long':
        # Проверка реальной длины шага. Здесь ожидание на стороне отправителя
        # стенда, не проверка таймера хаба или квитанции самого адаптера.
        start = time.monotonic()
        gate = threading.Timer(180, server.release.set)
        gate.daemon = True
        gate.start()
        cli.until('execution.succeeded')
        duration = time.monotonic() - start
        record('long.step', seconds=duration)
        require(duration >= 180 and len(server.requests) == 5, 'short or repeated step')
        check_tools(server)
        require(cli.history() == (held, [], False), 'early input')
        cli.ordinary(5, 'msg-AFTER')
        return
    # Это опыт над собственной очередью CLI, не алгоритм выдачи хаба.
    batch = [(message_id(i), f'msg-RESULT{i - 4}') for i in range(5, 11)]
    for n, (_, text) in enumerate(batch, 5):
        cli.submit(n, text)
    require(cli.history() == (held, [mid for mid, _ in batch], True), 'unexpected pending inputs')
    server.release.set()
    for i in range(5, 11):
        cli.until('inbox.delivered', i)
    cli.until('execution.succeeded')
    require(cli.history() == (held + batch, [], False), 'wrong queue history')
    require(len(server.requests) == 11, 'wrong request count')
    check_tools(server)
    expected_users = [text for _, text in held + batch]
    for i, (seen, _) in enumerate(server.requests[4:]):
        require(seen == expected_users[:4 + i], 'out of order or merged inputs')
    # Тот же способ после закрытия границы начинает новое исполнение.
    # Это контроль риска, не разрешение на повтор и не проверка допуска хаба.
    record('boundary.closed')
    cli.ordinary(11, 'msg-LATE')
    require(len(server.requests) == 12, 'unexpected late request count')


def main(digest, version, mode):
    signal.alarm(240 if mode == 'long' else 40)
    require(socket.if_nameindex() == [(1, 'lo')], 'network not isolated')
    require(not list(Path('/profile').iterdir()), 'profile not empty')
    with open('/opencode', 'rb') as binary:
        require(hashlib.file_digest(binary, 'sha256').hexdigest() == digest, 'unapproved binary')
    server = provider()
    stub.log = lambda **fields: record('mock', **fields)
    record('isolated', interfaces=['lo'], control=204)
    env = {'HOME': '/profile', 'PATH': '/usr/bin', 'OPENCODE_DISABLE_AUTOUPDATE': '1'}
    value = subprocess.check_output(['/opencode', '--version'], env=env, text=True).strip()
    require(value == 'opencode v' + version, 'pin mismatch')
    record('binary', version=value, sha256=digest)
    env['OPENCODE_PASSWORD'] = os.urandom(24).hex()
    with subprocess.Popen(['/opencode', 'serve', '--stdio', '--port', '0'], env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        try:
            return observe(Receiver(process, env['OPENCODE_PASSWORD']), server, mode)
        finally:
            server.release.set()
            server.stopped.set()
            process.stdin.close()
            record('exit', status=process.wait(timeout=10))
            require(process.returncode == 0, 'CLI exit error')


if __name__ == '__main__':
    sys.exit(main(*sys.argv[1:]))
