"""Нативные каналы без адаптера. Запускать только через cli-fixture-stdio.sh."""

import hashlib
import json
import os
import re
import signal
import socket
import subprocess
import sys
import threading
import uuid
from pathlib import Path

import stub


NAME, ENTRY, DIGEST, VERSION, MODE = sys.argv[1:]
BINARY = ['node', ENTRY] if NAME == 'pi' else [ENTRY]
ENV = {'HOME': '/profile', 'PATH': '/usr/bin', 'SHELL': '/bin/bash'}
MARKER = re.compile(r'msg-(ONE|STOP|THREE|TOOLS|RESULT[1-6]|LATE|NEXT)\b')
SESSION = str(uuid.uuid4())


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def record(event, **fields):
    with stub.LOCK:
        print(json.dumps(dict(event=event, **fields)), flush=True)


def action(port, number):
    command = f'curl -q -fsS http://127.0.0.1:{port}/tool/{number}'
    return {
        'pi': ('bash', {'command': command}),
        'claude': ('Bash', {'command': command}),
        'codex': ('exec_command', {'cmd': command, 'yield_time_ms': 10000}),
    }[NAME]


class Model(stub.Handler):
    # Двойник compose выдаёт одно действие. К той же порции добавляем второе
    # с независимым адресом и идентификатором в протоколе каждого CLI.
    def event(self, data, name=None):
        tool, args = action(self.server.server_port, 2)
        if NAME == 'pi':
            delta = data['choices'][0]['delta']
            if 'tool_calls' in delta:
                delta['tool_calls'].append({'index': 1, 'id': 'call_extra', 'type': 'function',
                                            'function': {'name': tool, 'arguments': json.dumps(args)}})
        super().event(data, name)
        if name == 'content_block_stop' and self.extra:
            block = {'type': 'tool_use', 'id': 'toolu_extra', 'name': tool, 'input': {}}
            delta = {'type': 'input_json_delta', 'partial_json': json.dumps(args)}
            for kind, fields in [('start', {'content_block': block}), ('delta', {'delta': delta}), ('stop', {})]:
                event = 'content_block_' + kind
                super().event(dict(type=event, index=1, **fields), event)
        if data.get('type') == 'response.output_item.done' and self.extra:
            item = dict(data['item'], id='fc_extra', call_id='extra', arguments=json.dumps(args))
            super().event(dict(data, output_index=1, item=item))

    extra = False

    def do_GET(self):
        root = Path(os.environ['E2E_ROOT'])
        if self.path == f'/control/{NAME}/{root.name}':
            (root / 'receiver/control').write_text('GET ' + self.path + '\n')
            self.send_response(204)
            self.end_headers()
        elif self.path in ('/tool/1', '/tool/2'):
            record('tool.start', path=self.path)
            self.server.tools.append(self.path)
            if self.path == '/tool/1':
                self.server.blocked.set()
                require(self.server.release.wait(15), 'tool barrier expired')
            self.reply_json(200, {'completed': self.path})
            record('tool.reply', path=self.path)
        else:
            self.reply_json(404, {})

    def answer(self, path, body):
        steps = stub.steps(path, body)
        markers = [m for kind, text in steps if kind == 'user' for m in MARKER.findall(text)]
        if not markers or not body.get('tools'):
            record('auxiliary', path=path, markers=markers)
            return super().answer(path, body)
        results = [text for kind, text in steps if kind == 'result']
        self.extra = markers[-1] == 'TOOLS' and not results
        completed = [match for text in results for match in re.findall(r'"completed": "(/tool/[12])"', text)]
        record('provider', path=path, markers=markers, completed=completed)
        if results:
            self.server.results.append(completed)
        self.server.requests.append(markers)
        if markers[-1] == 'STOP':
            self.server.stopping.set()
            require(self.server.stopped.wait(12), 'stop barrier expired')
            return
        return super().answer(path, body)


def setup():
    require(socket.if_nameindex() == [(1, 'lo')], 'network not isolated')
    require(not list(Path('/profile').iterdir()), 'profile not empty')
    with open(ENTRY, 'rb') as binary:
        require(hashlib.file_digest(binary, 'sha256').hexdigest() == DIGEST, 'unapproved binary')
    stub.log = lambda **fields: record('mock', **fields)
    server = stub.ThreadingHTTPServer(('127.0.0.1', 0), Model)
    server.requests, server.tools, server.results = [], [], []
    server.blocked, server.release = threading.Event(), threading.Event()
    server.stopping, server.stopped = threading.Event(), threading.Event()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_port
    subprocess.run(['bash', '-ec', 'source /fixture.sh; fixture_probe "$1"', 'probe', str(port)], check=True)
    version = subprocess.check_output(BINARY + ['--version'], env=ENV, text=True).strip()
    require(VERSION in version.split(), 'pin mismatch')
    record('isolated', version=version, sha256=DIGEST, interfaces=['lo'], control=204)
    base = f'http://127.0.0.1:{port}'
    if NAME == 'pi':
        config = Path('/profile/.pi/agent/models.json')
        config.parent.mkdir(parents=True, exist_ok=True)
        provider = {'name': 'Mock', 'baseUrl': base + '/v1', 'api': 'openai-completions',
                    'apiKey': 'dummy', 'models': [{'id': 'm', 'name': 'm', 'reasoning': False,
                    'input': ['text'], 'contextWindow': 32000, 'maxTokens': 1000}]}
        config.write_text(json.dumps({'providers': {'mock': provider}}))
    elif NAME == 'codex':
        config = Path('/profile/.codex/config.toml')
        config.parent.mkdir(exist_ok=True)
        config.write_text(f'''model = "gpt-5.5"
model_provider = "mock"
[model_providers.mock]
name = "mock"
base_url = "{base}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
''')
    else:
        ENV.update(ANTHROPIC_BASE_URL=base, ANTHROPIC_API_KEY='dummy',
                   CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC='1')
    return server


def command(resume):
    if NAME == 'pi':
        return ['--mode', 'rpc', '--no-extensions', '--no-mcp', '--session-id', SESSION,
                '--provider', 'mock', '--model', 'm', '--thinking', 'off']
    if NAME == 'codex':
        return ['app-server', '--listen', 'stdio://']
    return ['-p', '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose',
            '--replay-user-messages', '--include-partial-messages', '--strict-mcp-config',
            '--model', 'sonnet', '--permission-mode', 'bypassPermissions',
            '--resume' if resume else '--session-id', SESSION]


class Channel:
    def __init__(self, resume=None):
        self.thread = resume
        self.proc = subprocess.Popen(BINARY + command(resume), env=ENV, text=True,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.history = []
        self.turn = None
        self.status = None

    def close(self, interrupted=False):
        self.proc.stdin.close()
        try:
            code = self.proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
            code = self.proc.wait(timeout=4)
        record('exit', status=code)
        expected = 1 if interrupted and NAME == 'claude' else 0
        require(code == expected, 'unexpected CLI exit')

    def send(self, **frame):
        record('send', type=frame.get('method', frame.get('type')), id=frame.get('id', frame.get('uuid')))
        self.proc.stdin.write(json.dumps(frame) + '\n')
        self.proc.stdin.flush()

    def wait(self, predicate):
        for line in self.proc.stdout:
            frame = json.loads(line)
            self.history.append(frame)
            self.observe(frame)
            if predicate(frame):
                return frame
        raise RuntimeError('unexpected EOF')

    def observe(self, frame):
        kind = frame.get('method', frame.get('type'))
        if NAME == 'pi':
            if kind == 'message_start' and frame['message']['role'] == 'user':
                record('user', markers=MARKER.findall(json.dumps(frame['message']['content'])))
            elif kind in ('response', 'agent_start', 'agent_settled', 'agent_end', 'turn_start', 'turn_end'):
                record(kind, id=frame.get('id'), command=frame.get('command'), success=frame.get('success'),
                       data=str(frame.get('data'))[:100] if frame.get('command') in ('prompt', 'steer') else None,
                       aborted=frame.get('aborted'))
        elif NAME == 'codex':
            p = frame.get('params', {})
            if kind == 'thread/status/changed':
                self.status = p['status']['type']
                record(kind, status=self.status)
            if kind in ('turn/started', 'turn/completed'):
                record(kind, turn=p['turn']['id'], status=p['turn']['status'])
            if kind == 'item/started' and p['item']['type'] == 'userMessage':
                record('user', id=p['item'].get('clientId'), turn=p['turnId'])
            if 'id' in frame:
                record('response', id=frame['id'], error=frame.get('error', {}).get('code'))
        elif kind == 'command_lifecycle':
            record('command', id=frame['command_uuid'], state=frame['state'])
        elif kind in ('user', 'assistant', 'result', 'control_response'):
            record(kind, id=frame.get('uuid'), linked=frame.get('user_message_uuid'),
                   linked_many=frame.get('user_message_uuids'), subtype=frame.get('subtype'),
                   error=frame.get('is_error'))

    def rpc(self, method, params):
        uid = str(uuid.uuid4())
        self.send(method=method, id=uid, params=params)
        reply = self.wait(lambda f: f.get('id') == uid)
        require('result' in reply, 'RPC rejected: ' + method)
        return reply['result']

    def start(self):
        if NAME == 'codex':
            self.rpc('initialize', {'clientInfo': {'name': 'fixture', 'version': '1'},
                                    'capabilities': {'experimentalApi': True}})
            self.send(method='initialized')
            opts = {'cwd': '/work', 'approvalPolicy': 'never', 'sandbox': 'danger-full-access'}
            if self.thread:
                opts['threadId'] = self.thread
            data = self.rpc('thread/resume' if self.thread else 'thread/start', opts)
            require(not self.thread or self.thread == data['thread']['id'], 'wrong thread')
            self.thread = data['thread']['id']
        else:
            self.thread = SESSION

    def prompt(self, text, active=False, expected=None):
        uid = str(uuid.uuid4())
        record('input', id=uid, markers=MARKER.findall(text), steer_path=active)
        if NAME == 'pi':
            self.send(type='steer' if active else 'prompt', id=uid, message=text)
        elif NAME == 'claude':
            self.send(type='user', uuid=uid, session_id=SESSION, parent_tool_use_id=None,
                      message={'role': 'user', 'content': text})
        else:
            fields = {'threadId': self.thread, 'clientUserMessageId': uid,
                      'input': [{'type': 'text', 'text': text}]}
            if active:
                self.send(id=uid, method='turn/steer', params=dict(fields, expectedTurnId=expected or self.turn))
            else:
                self.turn = self.rpc('turn/start', fields)['turn']['id']
        return uid

    def interrupt(self):
        if NAME == 'pi':
            self.send(type='abort', id='stop')
        elif NAME == 'claude':
            self.send(type='control_request', request_id='stop', request={'subtype': 'interrupt'})
        else:
            self.send(id='stop', method='turn/interrupt', params={'threadId': self.thread, 'turnId': self.turn})

    def finish(self, stopped=False):
        if NAME == 'pi':
            result = self.wait(lambda f: f['type'] == 'agent_settled')
            require(result['aborted'] is stopped, 'wrong Pi outcome')
        elif NAME == 'claude':
            result = self.wait(lambda f: f['type'] == 'result')
            require(result['is_error'] is stopped, 'wrong Claude outcome')
        else:
            result = self.wait(lambda f: f.get('method') == 'turn/completed' and f['params']['turn']['id'] == self.turn)
            require(result['params']['turn']['status'] == ('interrupted' if stopped else 'completed'),
                    'wrong Codex outcome')
            if self.status != 'idle':
                self.wait(lambda f: self.status == 'idle')
        return result

    def addressed(self, offset, result, markers):
        frames = self.history[offset:]
        if NAME == 'pi':
            # У message_start нет ID команды. Сверяем всю закрытую последовательность
            # при одном писателе без расширений; не переносим это на рабочий адаптер.
            users = [MARKER.findall(json.dumps(f['message']['content'])) for f in frames
                     if f['type'] == 'message_start' and f['message']['role'] == 'user']
            require(users == [[m] for m in markers], 'wrong Pi message order')
            require(sum(f['type'] == 'agent_start' for f in frames) == 1, 'unexpected agent restart')
            replies = [f for f in frames if f['type'] == 'response' and f['command'] in ('prompt', 'steer')]
            require(all(f['success'] and f['data']['disposition'] == ('started' if i == 0 else 'queued')
                        for i, f in enumerate(replies)), 'wrong Pi response')
            return [f['id'] for f in replies]
        if NAME == 'codex':
            items = [f['params'] for f in frames if f.get('method') == 'item/started'
                     and f['params']['item']['type'] == 'userMessage']
            require(all(p['threadId'] == self.thread and p['turnId'] == self.turn for p in items),
                    'unexpected thread or turn')
            require(sum(f.get('method') == 'turn/started' for f in frames) == 1, 'unexpected new turn')
            return [p['item']['clientId'] for p in items]
        require(result['session_id'] == self.thread, 'wrong Claude session')
        started = [f['command_uuid'] for f in frames if f['type'] == 'command_lifecycle'
                   and f['state'] == 'started']
        require(result['user_message_uuids'] == started, 'unlinked Claude result')
        return started


def exercise(cli, server):
    tool, args = action(server.server_port, 1)
    start = len(cli.history)
    previous = cli.turn
    ids = [cli.prompt(f'msg-TOOLS CALL[{tool}]' + json.dumps(args) + 'ENDCALL')]
    require(server.blocked.wait(8), 'no tool')
    if NAME == 'codex':
        stale = cli.prompt('msg-LATE', True, previous)
        response = cli.wait(lambda f: f.get('id') == stale)
        record('stale.reply', error=response.get('error', {}).get('message'))
        expected = f'expected active turn id `{previous}` but found `{cli.turn}`'
        require(response['error']['message'] == expected, 'missing targeted stale refusal')
    for i in range(1, 7):
        uid = cli.prompt(f'msg-RESULT{i}', True)
        ids.append(uid)
        if NAME == 'claude':
            queued = cli.wait(lambda f: f.get('command_uuid') == uid)
            require(queued['state'] == 'queued', 'missing queue event')
        else:
            reply = cli.wait(lambda f: f.get('id') == uid)
            require('error' not in reply, 'active input refused')
    require(len(server.requests) == 4 and server.requests[-1] == ['ONE', 'STOP', 'THREE', 'TOOLS'],
            'provider called before release')
    record('release')
    server.release.set()
    result = cli.finish()
    markers = ['TOOLS'] + [f'RESULT{i}' for i in range(1, 7)]
    require(cli.addressed(start, result, markers) == ids, 'active command mismatch')
    paths = ['/tool/1', '/tool/2']
    require(sorted(server.tools) == paths, 'wrong tool count')
    history = ['ONE', 'STOP', 'THREE'] + markers
    expected = [history[:i] for i in range(5, 11)] if NAME == 'pi' else [history]
    require(server.requests[4:] == expected, 'missing or repeated results')
    require(len(server.results) == len(expected) and all(sorted(r) == paths for r in server.results),
            'missing tool completion')
    record('boundary.closed', ids=ids)
    start = len(cli.history)
    # На этот раз тот же путь пробуем при доказанном конце хода.
    uid = cli.prompt('msg-LATE', True)
    if NAME == 'codex':
        response = cli.wait(lambda f: f.get('id') == uid)
        record('late.reply', error=response.get('error', {}).get('message'))
        require(response['error']['message'] == 'no active turn to steer', 'unknown late outcome')
        thread = cli.rpc('thread/read', {'threadId': cli.thread, 'includeTurns': True})['thread']
        turns = [(t['id'], t['status'], [it.get('clientId') for it in t['items']
                  if it['type'] == 'userMessage']) for t in thread['turns']]
        record('late.history', turns=turns)
        require(len(turns) == 4 and turns[-1] == (cli.turn, 'completed', ids), 'wrong Codex history')
        require(server.requests[-1] == history, 'late input reached provider')
    elif NAME == 'pi':
        reply = cli.wait(lambda f: f.get('id') == uid)
        require(reply['success'] and reply['data']['disposition'] == 'queued', 'missing queue response')
        cli.send(type='get_state', id='state')
        state = cli.wait(lambda f: f.get('id') == 'state')
        record('late.state', streaming=state['data']['isStreaming'], pending=state['data'].get('pendingMessageCount'))
        require(not state['data']['isStreaming'] and state['data']['pendingMessageCount'] == 1,
                'unexpected idle queue')
        cli.prompt('msg-NEXT')
        cli.finish()
        require(server.requests[-1] == history + ['NEXT', 'LATE'], 'unexpected pending message order')
    else:
        result = cli.finish()
        require(cli.addressed(start, result, ['LATE']) == [uid], 'missing late command')
        require(server.requests[-1] == history + ['LATE'], 'wrong late history')


def main():
    signal.alarm(28)
    server = setup()
    cli = Channel()
    try:
        cli.start()
        one = cli.prompt('msg-ONE')
        require(cli.addressed(0, cli.finish(), ['ONE']) == [one], 'wrong ordinary command')
        start = len(cli.history)
        stop = cli.prompt('msg-STOP')
        require(server.stopping.wait(6), 'provider not reached')
        cli.interrupt()
        result = cli.finish(stopped=True)
        require(cli.addressed(start, result, ['STOP']) == [stop], 'wrong interrupted command')
        server.stopped.set()
    finally:
        cli.close(interrupted=True)
    cli = Channel(cli.thread)
    try:
        cli.start()
        third = cli.prompt('msg-THREE')
        observed = cli.addressed(0, cli.finish(), ['THREE'])
        require(observed == [third], 'wrong resumed command')
        require(server.requests == [['ONE'], ['ONE', 'STOP'], ['ONE', 'STOP', 'THREE']], 'wrong controls')
        record('resumed', id=third)
        expected = stop if MODE == 'wrong-id' else third
        if observed != [expected]:
            record('mismatch', expected=expected, observed=observed)
            return 41
        if MODE == 'active':
            exercise(cli, server)
    finally:
        server.release.set()
        cli.close()


if __name__ == '__main__':
    sys.exit(main())
