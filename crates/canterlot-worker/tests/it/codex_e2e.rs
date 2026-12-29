#![forbid(unsafe_code)]

//! Сквозные тесты Codex (задача 7 плана 2b). Поддельный app-server — скрипт
//! python: ждёт методы адаптера, пишет кадры свидетельства с перезаписями id.
//! Настоящий `codex` не запускается (кроме отметки live smoke владельцем).

use canterlot_proto::goals::GoalAction;
use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use canterlot_worker::{
    adapter::{
        self, Adapter, AdapterContext, AdapterEvent, BlockKind, CloseMode, ForkSpec, Phase,
        StartSpec, SteerOutcome, Transmission, TransmitOutcome,
        codex::{CodexCatalog, input::model_entries},
    },
    config::CodexConfig,
    containment::TreeContainment,
};

use canterlot_worker::adapter::codex::home::TempDirPolicy;
use serde_json::{Value, json};
use std::{path::Path, path::PathBuf, time::Duration};
use tempfile::TempDir;
use uuid::Uuid;

use crate::fake_exec;

const WAIT: Duration = Duration::from_secs(15);

// Только локальные трубы. Скрипт ждёт строки stdin с `method`, иначе считает
// ответом: отдаёт накопленное до следующей входящей строки с методом.
// Перезаписи: id ответов, clientId userMessage за ходом, omitted → фикстура,
// err → stderr, неизвестный метод → `{}` (или фикстура), `@exit` → выход,
// `__raw__` → сырая строка, `dir: sleep` → пауза на `data` мс.
// Ответ может взять правку из запроса (`__echo__: "thread"`) и поверх неё
// `__override__`; `await` ждёт входящую строку по частичному совпадению
// (тип id значим) и только затем отдаёт накопленное дальше; форк с
// `beforeTurnId` разыгрывает историю источника из `source-history.json`
// и кладёт в рабочий каталог ветки ходы до разреза.
pub(crate) const REPLAY: &str = r#"#!/usr/bin/env python3
import json, sys, pathlib, time, hashlib, os
d = pathlib.Path(__file__).parent
if '--version' in sys.argv:
    v = (d/'version').read_text().strip() if (d/'version').exists() else 'codex-cli 0.164.0'
    print(v); sys.exit(0)
log = (d/'stdin.log').open('a')
def fx(method):
    p = d/'fixtures'/(method.replace('/','_')+'.json')
    return json.loads(p.read_text()) if p.exists() else None
lines = []
for raw in (d/'evidence.jsonl').read_text().splitlines():
    raw = raw.strip()
    if raw: lines.append(json.loads(raw))
def data(w): return w.get('data')
def is_in_method(w):
    return w.get('dir')=='in' and isinstance(data(w),dict) and 'method' in data(w)
def omitted(dd):
    return isinstance(dd,dict) and isinstance(dd.get('result'),str) and dd['result'].startswith('<omitted')
idmap = {}; clients = {}; cur = ''; pos = 0
pending_await = None
request_params = {}
def sandbox_obj(mode):
    return {'read-only': {'type':'readOnly','networkAccess':False},
            'danger-full-access': {'type':'dangerFullAccess'},
            'workspace-write': {'type':'workspaceWrite'}}.get(mode, {'type':'readOnly','networkAccess':False})
def merge(dst, src):
    for k, v in src.items():
        if isinstance(v,dict) and isinstance(dst.get(k),dict): merge(dst[k],v)
        else: dst[k] = v
def echo_response(dd):
    res = dd.get('result') if isinstance(dd,dict) else None
    if not isinstance(res,dict): return
    if res.pop('__echo__',None) == 'thread':
        p = request_params if isinstance(request_params,dict) else {}
        if p.get('cwd'):
            res['cwd'] = p['cwd']
            res.setdefault('thread',{})['cwd'] = p['cwd']
        if p.get('model'):
            res['model'] = p['model']
            res.setdefault('thread',{})['model'] = p['model']
        if p.get('approvalPolicy'): res['approvalPolicy'] = p['approvalPolicy']
        if isinstance(p.get('sandbox'),str): res['sandbox'] = sandbox_obj(p['sandbox'])
    ov = res.pop('__override__',None)
    if isinstance(ov,dict): merge(res,ov)
def branch_replay(params):
    cut = params.get('beforeTurnId')
    if not cut: return
    src = d/'source-history.json'
    if not src.exists(): return
    def sha(p): return hashlib.sha256(p.read_bytes()).hexdigest()
    before = sha(src)
    hist = json.loads(src.read_text())
    # Опущенное поле CLI унаследовал бы от источника: двойник подставляет его значения,
    # чтобы запуск без явной политики или каталога не прошёл проверку ответа.
    for key, fallback in (('cwd', hist.get('cwd')),
                          ('approvalPolicy', hist.get('approvalPolicy')),
                          ('sandbox', hist.get('sandbox'))):
        if not params.get(key) and fallback is not None:
            params[key] = fallback
    kept = []; found = False
    for turn in hist.get('turns',[]):
        if turn.get('id') == cut:
            found = True; break
        kept.append(turn)
    cwd = params.get('cwd') or ''
    (d/'fork-source-hash-before').write_text(before)
    (d/'fork-source-hash-after').write_text(sha(src))
    (d/'fork-cwd').write_text(cwd)
    (d/'fork-cut-found').write_text('1' if found else '0')
    (d/'fork-policy.json').write_text(json.dumps({'approvalPolicy': params.get('approvalPolicy'), 'sandbox': params.get('sandbox')}))
    if cwd and pathlib.Path(cwd).is_dir():
        (pathlib.Path(cwd)/'branch-history.json').write_text(json.dumps({'forkedFrom': params.get('threadId'), 'cwd': cwd, 'turns': kept}))
def subset(spec, value):
    if isinstance(spec,dict):
        return isinstance(value,dict) and all(k in value and subset(v,value[k]) for k,v in spec.items())
    return type(spec) is type(value) and spec==value
def todo_roundtrip(enabled):
    import socket, tomllib
    with socket.socket(socket.AF_UNIX) as ready:
        ready.connect(str(d/'turn.sock'))
        assert ready.recv(1) == b''
    config = tomllib.loads('\n'.join(x for x in sys.argv if x.startswith('mcp_servers.canterlot.')))['mcp_servers']['canterlot']
    sock = socket.socket(socket.AF_UNIX)
    sock.connect(config['args'][-1])
    sock.sendall(('canterlot-relay '+config['env']['CANTERLOT_MCP_SECRET']+'\n').encode())
    reader = sock.makefile('rb')
    def send(method, params, rid=None):
        msg = dict(jsonrpc='2.0', method=method, params=params)
        if rid is not None: msg['id'] = rid
        sock.sendall((json.dumps(msg)+'\n').encode())
        if rid is not None:
            response = json.loads(reader.readline())
            assert response['id'] == rid
            return response
    init = send('initialize', {'protocolVersion':'2025-11-25'}, 1)
    assert ('todo_write' in init['result']['instructions']) == enabled
    send('notifications/initialized', {})
    tools = send('tools/list', {}, 2)['result']['tools']
    assert sum(t['name']=='todo_write' for t in tools) == int(enabled)
    def frame(method, **params):
        print(json.dumps(dict(method=method, params=params)), flush=True)
    def write(n, todos, thread='thread-mini', turn='turn-1', cancel=False, fail=False, reject=False):
        item = dict(type='mcpToolCall', id='check-'+str(n), server='canterlot', tool='todo_write',
                    status='inProgress', arguments=dict(todos=todos))
        params = dict(threadId=thread, turnId=turn, item=item)
        frame('item/started', **params)
        reply = send('tools/call', dict(name=item['tool'], arguments=item['arguments'],
                     _meta=dict(threadId=thread, sessionId='thread-mini', callId=item['id'])), n)
        assert ('error' in reply) == reject
        if cancel:
            send('notifications/cancelled', dict(requestId=n))
            send('ping', {}, 100)
        item.update(status='failed' if fail or reject else 'completed', result=reply.get('result'))
        return params
    def complete(params):
        frame('item/completed', **params)
        frame('item/completed', **params)
    # Codex 0.180.0: id запроса relay и callId элемента app-server различаются.
    raw = {"jsonrpc":"2.0", "id":73, "method":"tools/call", "params":{
        "name":"todo_write", "arguments":{"todos":[{"content":"one","status":"in_progress"}]},
        "_meta":{"threadId":"thread-mini", "sessionId":"thread-mini", "callId":"call_first",
                 "x-codex-turn-metadata":{"turn_id":"turn-1","codex_version":"0.180.0"}}}}
    args = raw['params']['arguments']
    meta = raw['params']['_meta']
    if enabled:
        missing = dict(name='todo_write', arguments=args)
        stale = dict(meta, **{'x-codex-turn-metadata':{'turn_id':'old'}})
        for rid, params in [('call_first', missing), (71, dict(missing, _meta=stale)),
                            (72, dict(missing, arguments=dict(args, _meta=meta)))]:
            assert send('tools/call', params, rid).get('error', {}).get('code') == -32602, rid
        assert 'result' in send('ping', {}, 74)
    item = dict(type='mcpToolCall', id='call_first', server='canterlot', tool='todo_write',
                status='inProgress', arguments=args)
    first = dict(threadId='thread-mini', turnId='turn-1', item=item)
    frame('item/started', **first)
    sock.sendall((json.dumps(raw)+'\n').encode())
    reply = json.loads(reader.readline())
    assert reply['id'] == 73 and ('result' in reply) == enabled
    item.update(status='completed' if enabled else 'failed', result=reply.get('result'))
    if enabled:
        complete(dict(first, item=dict(item, id='73', status='failed')))
        complete(write(4, first['item']['arguments']['todos'], thread='child', reject=True))
        failed = dict(first['item'], status='failed')
        complete(dict(first, threadId='child', item=failed))
        for field in [dict(server='other'), dict(tool='other'), dict(environmentId='foreign')]:
            complete(dict(first, item=dict(failed, **field)))
        complete(first)
        complete(write(5, [], turn='old'))
        complete(write(6, [], cancel=True))
        complete(write(7, [], fail=True))
        complete(write(8, [dict(content='CANARY', status='unknown')], reject=True))
        frame('turn/plan/updated', threadId='thread-mini', turnId='turn-1',
              plan=[dict(step='native', status='pending')])
        late = write(9, [dict(content='old', status='pending')])
        complete(write(10, [dict(content='one', status='completed'), dict(content='two', status='cancelled')]))
        complete(late)
        complete(write(11, []))
    else:
        complete(first)
    # До конца хода соединение живо, как у relay.
    return sock, reader
def out(w):
    global pending_await, todo_connection
    dd = data(w)
    if w.get('dir')=='todo':
        todo_connection = todo_roundtrip(dd); return
    if w.get('dir')=='await':
        pending_await = dd; return
    if w.get('dir')=='sleep':
        time.sleep(dd/1000); return
    if isinstance(dd,str):
        if dd == '@exit': sys.exit(0)
        return
    if isinstance(dd,dict) and '__raw__' in dd:
        print(dd['__raw__'],flush=True); return
    if w.get('dir')=='err':
        sys.stderr.write(dd if isinstance(dd,str) else json.dumps(dd)); sys.stderr.write('\n'); sys.stderr.flush(); return
    if w.get('dir')!='out': return
    dd = json.loads(json.dumps(dd))
    if omitted(dd):
        rid = dd.get('id'); aid = idmap.get(json.dumps(rid,sort_keys=True),rid)
        f = fx(cur)
        print(json.dumps({'id':aid,'result':f if f is not None else {}}),flush=True); return
    if 'id' in dd and 'method' not in dd:
        k = json.dumps(dd['id'],sort_keys=True)
        if k in idmap: dd['id'] = idmap[k]
    if 'method' not in dd: echo_response(dd)
    p = dd.get('params')
    if isinstance(p,dict):
        it = p.get('item')
        if isinstance(it,dict) and it.get('type')=='userMessage':
            c = clients.get(p.get('threadId'))
            if c is not None: it['clientId'] = c
    print(json.dumps(dd),flush=True)
def flush():
    global pos
    while pos < len(lines) and pending_await is None and not is_in_method(lines[pos]):
        w = lines[pos]
        if w.get('dir') != 'in': out(w)
        pos += 1
while True:
    raw = sys.stdin.readline()
    if not raw: break
    log.write(raw); log.flush()
    try: msg = json.loads(raw)
    except: continue
    if pending_await is not None:
        if isinstance(msg,dict) and subset(pending_await,msg):
            pending_await = None; flush()
        continue
    m = msg.get('method') if isinstance(msg,dict) else None
    if not isinstance(m,str):
        flush(); continue
    request_params = msg.get('params') if isinstance(msg.get('params'),dict) else {}
    if m in ('turn/start', 'turn/steer'):
        p = msg.get('params') or {}
        if m == 'turn/start' and not (d/'first-turn-cwd').exists():
            (d/'first-turn-cwd').write_text(os.getcwd())
        if p.get('threadId') and p.get('clientUserMessageId'):
            clients[p['threadId']] = p['clientUserMessageId']
    flush()
    j = pos
    while j < len(lines):
        w = lines[j]
        if is_in_method(w) and data(w).get('method') == m: break
        j += 1
    if j < len(lines):
        rec = data(lines[j])
        if 'id' in msg and isinstance(rec,dict) and 'id' in rec:
            idmap[json.dumps(rec['id'],sort_keys=True)] = msg['id']
        if m == 'thread/fork': branch_replay(request_params)
        cur = m; pos = j+1; flush()
    elif m != 'initialized' and 'id' in msg:
        f = fx(m)
        print(json.dumps({'id':msg['id'],'result':f if f is not None else {}}),flush=True)
"#;

// Поддельный app-server для целей: состояние живёт между запросами, поэтому
// проверяется не только метод, но и параметры `thread/goal/set`. Отсутствие
// `tokenBudget` сохраняет прежний бюджет, явное число его меняет, `null` сбрасывает.
pub(crate) const GOAL_REPLAY: &str = r#"#!/usr/bin/env python3
import json, sys, pathlib
d = pathlib.Path(__file__).parent
if '--version' in sys.argv:
    print('codex-cli 0.177.3'); sys.exit(0)
log = (d/'stdin.log').open('a')
state = d/'goal-state.json'
def load():
    try: return json.loads(state.read_text())
    except (FileNotFoundError, json.JSONDecodeError): return None
def store(goal):
    if goal is None:
        try: state.unlink()
        except FileNotFoundError: pass
    else: state.write_text(json.dumps(goal, sort_keys=True))
def fail(rid, message):
    print(json.dumps({'id': rid, 'error': {'code': -32000, 'message': message}}), flush=True)
def goal_value(g):
    return {'threadId': g['threadId'], 'objective': g['objective'], 'status': g['status'],
            'tokensUsed': g.get('tokensUsed', 0), 'timeUsedSeconds': g.get('timeUsedSeconds', 0),
            'tokenBudget': g.get('tokenBudget'), 'createdAt': g.get('createdAt', 100),
            'updatedAt': g.get('updatedAt', 120)}
def thread_result(p):
    sandbox = p.get('sandbox') if isinstance(p.get('sandbox'), str) else 'read-only'
    return {'approvalPolicy': p.get('approvalPolicy') or 'on-request',
            'model': 'gpt-6-luna',
            'sandbox': {'type': 'dangerFullAccess'} if sandbox == 'danger-full-access'
                       else {'type': 'readOnly', 'networkAccess': False},
            'instructionSources': [],
            'thread': {'id': 'thread-goal', 'model': 'gpt-6-luna', 'cliVersion': '0.177.3'}}
for raw in sys.stdin:
    log.write(raw); log.flush()
    try: msg = json.loads(raw)
    except json.JSONDecodeError: continue
    method = msg.get('method')
    if not isinstance(method, str): continue
    rid = msg.get('id')
    p = msg.get('params') if isinstance(msg.get('params'), dict) else {}
    if method == 'initialize': result = {'codexHome': str(d/'home')}
    elif method == 'account/read': result = {'account': {'type': 'chatgpt'}, 'requiresOpenaiAuth': True}
    elif method == 'config/read': result = {'config': {}, 'origins': {}, 'layers': []}
    elif method == 'model/list':
        fixture = d/'fixtures'/'model_list.json'
        result = json.loads(fixture.read_text()) if fixture.exists() else {'data': []}
    elif method == 'thread/start': result = thread_result(p)
    elif method == 'thread/goal/set':
        objective = p.get('objective')
        current = load()
        if objective == 'malformed-goal':
            result = {'goal': {'objective': 7, 'status': 'active',
                               'tokenBudget': current.get('tokenBudget') if current else None}}
        elif objective == 'missing-goal': result = {}
        elif objective == 'bad-budget':
            result = {'goal': {'threadId': 'thread-goal', 'objective': 'neutral objective',
                               'status': 'active', 'tokenBudget': 'invalid'}}
        elif objective == 'zero-budget':
            result = {'goal': {'threadId': 'thread-goal', 'objective': 'neutral objective',
                               'status': 'active', 'tokenBudget': 0}}
        elif objective == 'wrong-thread':
            result = {'goal': {'threadId': 'other-thread', 'objective': 'neutral objective',
                               'status': 'active', 'tokenBudget': None}}
        elif objective == 'legacy-shape':
            result = {'goal': {'objective': 'neutral objective', 'status': 'active',
                               'tokenBudget': None}}
        elif objective == 'null-thread':
            result = {'goal': {'threadId': None, 'objective': 'neutral objective',
                               'status': 'active', 'tokenBudget': None}}
        elif objective == 'null-budget':
            result = {'goal': {'threadId': 'thread-goal', 'objective': 'neutral objective',
                               'status': 'active', 'tokenBudget': None}}
        elif objective == 'omitted-budget':
            result = {'goal': {'threadId': 'thread-goal', 'objective': 'neutral objective',
                               'status': 'active'}}
        elif objective == 'unknown-fields':
            result = {'goal': {'threadId': 'thread-goal', 'objective': 'neutral objective',
                               'status': 'active', 'tokenBudget': 9_000, 'unexpected': {'x': 1}},
                      'extra': 'ignored'}
        elif objective == 'reject-goal':
            fail(rid, 'goal rejected'); continue
        else:
            status = p.get('status')
            if objective is not None and not isinstance(objective, str):
                fail(rid, 'invalid objective'); continue
            if status not in ('active', 'paused'):
                fail(rid, 'invalid status'); continue
            if current is None:
                if objective is None:
                    fail(rid, 'no goal'); continue
                current = {'threadId': p.get('threadId'), 'objective': objective,
                           'status': status, 'tokenBudget': None, 'createdAt': 100}
            if objective is not None: current['objective'] = objective
            current['threadId'] = p.get('threadId') or current['threadId']
            current['status'] = status
            if 'tokenBudget' in p:
                budget = p['tokenBudget']
                if budget is None: current['tokenBudget'] = None
                elif isinstance(budget, int) and not isinstance(budget, bool) and budget > 0:
                    current['tokenBudget'] = budget
                else:
                    fail(rid, 'invalid budget'); continue
            current['updatedAt'] = current.get('updatedAt', 120) + 10
            store(current)
            result = {'goal': goal_value(current)}
    elif method == 'thread/goal/clear':
        store(None)
        result = {} if (d/'legacy-clear').exists() else {
            'cleared': True, 'threadId': 'unrelated-thread', 'metrics': {'x': 1}}
    else: result = {}
    if rid is not None: print(json.dumps({'id': rid, 'result': result}), flush=True)
"#;

pub(crate) fn repo_fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/it/fixtures/codex")
}

fn write_lines(dir: &TempDir, name: &str, lines: &[String]) {
    std::fs::write(dir.path().join(name), lines.join("\n") + "\n").unwrap();
}

fn evidence_slice(name: &str, from: usize, to: usize) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/stage0/evidence/codex")
        .join(format!("{name}.jsonl"));
    std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .enumerate()
        .filter(|(index, _)| (from..=to).contains(&(index + 1)))
        .map(|(_, line)| line.to_owned())
        .collect()
}

fn w(dir: &str, data: Value) -> String {
    serde_json::to_string(&json!({"dir": dir, "data": data})).unwrap()
}

fn w_in(id: i64, method: &str, params: Value) -> String {
    w("in", json!({"id": id, "method": method, "params": params}))
}

fn w_in_notification(method: &str) -> String {
    w("in", json!({"method": method, "params": {}}))
}

fn w_out(data: Value) -> String {
    w("out", data)
}

fn w_await(spec: Value) -> String {
    w("await", spec)
}

fn thread_result(thread: &str, model: &str) -> Value {
    json!({
        "approvalPolicy": "on-request",
        "model": model,
        "sandbox": {"networkAccess": false, "type": "readOnly"},
        "instructionSources": [],
        "thread": {"id": thread, "model": model, "cliVersion": "0.164.0"},
    })
}

/// Ответ форка, который берёт каталог, модель и политику из запроса, как настоящий
/// сервер; `overrides` меняет отдельные поля (для проверки отказа от чужого ребёнка).
fn fork_result(thread: &str, overrides: Value) -> Value {
    json!({
        "__echo__": "thread",
        "__override__": overrides,
        "approvalPolicy": "on-request",
        "model": "gpt-6-luna",
        "sandbox": {"networkAccess": false, "type": "readOnly"},
        "instructionSources": [],
        "thread": {"id": thread, "model": "gpt-6-luna", "cliVersion": "0.172.0"},
    })
}

fn handshake(thread: &str) -> Vec<String> {
    vec![
        w_in(0, "initialize", json!({"clientInfo": {"name": "t"}})),
        w_out(json!({"id": 0, "result": {"codexHome": "/h"}})),
        w_in_notification("initialized"),
        w_in(1, "account/read", json!({"refreshToken": false})),
        w_out(
            json!({"id": 1, "result": {"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true}}),
        ),
        w_in(2, "config/read", json!({})),
        w_out(json!({"id": 2, "result": "<omitted: test>"})),
        w_in(3, "thread/start", json!({})),
        w_out(json!({"id": 3, "result": thread_result(thread, "gpt-6-luna")})),
    ]
}

fn turn_exchange(request_id: i64, thread: &str, turn_id: &str) -> Vec<String> {
    vec![
        w_in(request_id, "turn/start", json!({})),
        w_out(
            json!({"id": request_id, "result": {"turn": {"id": turn_id, "status": "inProgress"}}}),
        ),
        w_out(json!({
            "method": "item/started",
            "params": {"threadId": thread, "turnId": turn_id,
                "item": {"id": "u-mini", "type": "userMessage", "clientId": "mini", "content": []}},
        })),
        w_out(json!({
            "method": "item/completed",
            "params": {"threadId": thread, "turnId": turn_id, "completedAtMs": 1,
                "item": {"id": "u-mini", "type": "userMessage", "clientId": "mini", "content": []}},
        })),
    ]
}

struct Fake {
    dir: TempDir,
    group: TreeContainment,
    adapter: Box<dyn Adapter>,
    spec: StartSpec,
}

impl Fake {
    fn new(evidence: Vec<String>) -> Self {
        Self::with_deadline(evidence, WAIT)
    }

    /// Свой app-server вместо скриптового повтора: состояние запоминает сам двойник.
    fn with_script(self, script: &str) -> Self {
        let exe = self.dir.path().join("fake-codex");
        fake_exec::write_executable(&exe, script, 0o700);
        self
    }

    fn with_deadline(evidence: Vec<String>, transmit_deadline: Duration) -> Self {
        Self::build(evidence, transmit_deadline, None, false)
    }

    /// Дом canterlot и дом владельца: нужны пресетам инструкций.
    fn with_home(evidence: Vec<String>) -> Self {
        Self::build(evidence, WAIT, None, true)
    }

    fn with_home_deadline(evidence: Vec<String>, transmit_deadline: Duration) -> Self {
        Self::build(evidence, transmit_deadline, None, true)
    }

    /// Короткая шкала рукопожатия: иначе проверка переноса sqlite ждала бы 30 секунд.
    fn with_timing(
        evidence: Vec<String>,
        handshake_step: Duration,
        backfill_timeout: Duration,
    ) -> Self {
        Self::build(
            evidence,
            WAIT,
            Some((handshake_step, backfill_timeout)),
            false,
        )
    }

    fn build(
        evidence: Vec<String>,
        transmit_deadline: Duration,
        timing: Option<(Duration, Duration)>,
        home: bool,
    ) -> Self {
        let dir = TempDir::new().unwrap();
        let exe = dir.path().join("fake-codex");
        fake_exec::write_executable(&exe, REPLAY, 0o700);
        write_lines(&dir, "evidence.jsonl", &evidence);
        std::os::unix::fs::symlink(repo_fixtures(), dir.path().join("fixtures")).unwrap();
        let exec_dir = dir.path().join("exec");
        let mut codex = CodexConfig {
            executable: exe,
            ..Default::default()
        };
        if home {
            let owner = dir.path().join("owner-home");
            std::fs::create_dir_all(&owner).unwrap();
            std::fs::write(owner.join("config.toml"), "model = \"x\"\n").unwrap();
            codex.home_dir = Some(dir.path().join("codex-home"));
            codex.owner_home = Some(owner);
            codex.home_policy = TempDirPolicy::Allow;
        }
        let adapter: Box<dyn Adapter> = match timing {
            Some((handshake_step, backfill_timeout)) => Box::new(
                canterlot_worker::adapter::codex::CodexAdapter::new(
                    codex,
                    exec_dir,
                    transmit_deadline,
                )
                .with_handshake_timing(handshake_step, backfill_timeout),
            ),
            None => {
                let context = AdapterContext {
                    transmit_deadline,
                    ready_deadline: transmit_deadline,
                    exec_dir,
                    claude_code: None,
                    codex: Some(codex),
                    opencode: None,
                    pi: None,
                    delegate_mcp_servers: Vec::new(),
                };
                adapter::registry_with("codex", &context).expect("Codex registered")
            }
        };
        let spec = StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 1,
            workdir: dir.path().into(),
            native_conversation_id: None,
            profile: "codex".into(),
            model: "gpt-6-luna".into(),
            effort: "low".into(),
            permission_mode: "ask".into(),
            instructions: canterlot_worker::adapter::InstructionSpec {
                mode: canterlot_worker::adapter::InstructionMode::Owner,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        };
        Self {
            dir,
            group: TreeContainment::new().unwrap(),
            adapter,
            spec,
        }
    }

    async fn start(&mut self) -> String {
        tokio::time::timeout(WAIT, self.adapter.start(&self.spec, &self.group))
            .await
            .unwrap()
            .unwrap()
            .native_conversation_id
    }

    async fn event(&mut self) -> AdapterEvent {
        tokio::time::timeout(WAIT, self.adapter.next_event())
            .await
            .expect("adapter event timeout")
    }

    fn tx(&self, text: &str) -> Transmission {
        Transmission {
            command_id: Uuid::now_v7(),
            attempt: 1,
            text: text.into(),
            files: vec![],
            settings: None,
        }
    }

    async fn send(&mut self, text: &str) -> (Uuid, Vec<AdapterEvent>) {
        let id = self.start_turn(text).await;
        (id, self.finish(id).await)
    }

    async fn start_turn(&mut self, text: &str) -> Uuid {
        let t = self.tx(text);
        let id = t.command_id;
        match tokio::time::timeout(WAIT, self.adapter.transmit(&t, &self.group))
            .await
            .unwrap()
        {
            TransmitOutcome::Accepted(proof) => {
                assert_eq!(proof.command_id, id);
                assert_eq!(proof.kind, "codex_user_message_item");
            }
            other => panic!("delivery: {other:?}"),
        }
        id
    }

    async fn finish(&mut self, id: Uuid) -> Vec<AdapterEvent> {
        let mut events = vec![];
        loop {
            let event = self.event().await;
            let done = matches!(
                event,
                AdapterEvent::RunFinished {
                    input_command_id,
                    ..
                } if input_command_id == id
            );
            events.push(event);
            if done {
                return events;
            }
        }
    }

    async fn decide(&mut self, request_id: &str, decision: &DecisionPayload) -> Value {
        use canterlot_worker::adapter::DecisionOutcome;
        match tokio::time::timeout(WAIT, self.adapter.deliver_decision(request_id, decision))
            .await
            .unwrap()
        {
            DecisionOutcome::Applied(proof) => {
                assert_eq!(proof.proof_kind, "codex_server_request_resolved");
                serde_json::to_value(&proof.payload).unwrap()
            }
            other => panic!("decision: {other:?}"),
        }
    }

    async fn close(&mut self) {
        tokio::time::timeout(WAIT, self.adapter.close(CloseMode::Graceful, &self.group))
            .await
            .unwrap()
            .unwrap();
    }

    fn stdin_log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("stdin.log")).unwrap_or_default()
    }

    // Ответ адаптера на запрос сервера `id` и события, накопленные за ожиданием.
    async fn reply_to(&mut self, id: i64) -> (Value, Vec<AdapterEvent>) {
        let mut events = vec![];
        for _ in 0..200 {
            let reply = self
                .stdin_log()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|line| line["id"] == id && line.get("method").is_none());
            if let Some(reply) = reply {
                return (reply, events);
            }
            if let Ok(event) =
                tokio::time::timeout(Duration::from_millis(25), self.adapter.next_event()).await
            {
                events.push(event);
            }
        }
        panic!("no reply to {id}: {events:?}");
    }

    fn stdin_methods(&self) -> Vec<String> {
        self.stdin_log()
            .lines()
            .filter_map(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()?
                    .get("method")?
                    .as_str()
                    .map(str::to_owned)
            })
            .collect()
    }

    fn final_text(events: &[AdapterEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::BlockFinal { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }
}

fn allow() -> DecisionPayload {
    DecisionPayload::Permission {
        behavior: PermissionBehavior::Allow,
        message: None,
    }
}

fn model_list_catalog() -> CodexCatalog {
    let text = std::fs::read_to_string(repo_fixtures().join("model_list.json")).unwrap();
    let result: Value = serde_json::from_str(&text).unwrap();
    CodexCatalog {
        version: canterlot_worker::adapter::codex::version::CliVersion::Verified("0.164.0".into()),
        models: model_entries(&result),
        sandbox_unavailable: "",
    }
}

#[test]
fn catalog_lists_codex_models_from_model_list_when_configured() {
    assert!(
        adapter::catalog_with(None, None, None, None, None)
            .iter()
            .all(|entry| entry.harness != "codex")
    );
    let catalog = model_list_catalog();
    let entries = adapter::catalog_with(None, None, Some(&catalog), None, None);
    let entry = entries
        .iter()
        .find(|entry| entry.harness == "codex")
        .unwrap();
    assert_eq!(entry.provider, "codex");
    assert_eq!(entry.title, "Codex");
    assert!(entry.images && entry.settings_midsession && entry.settings_midsession_effort);
    assert_eq!(
        entry.permission_modes,
        ["owner", "ask", "bypass", "read_only"]
    );
    let ids: Vec<&str> = entry.models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(ids[0], "gpt-6.1-sol", "default model first");
    assert!(ids.contains(&"gpt-6-luna"));
    let luna = entry
        .models
        .iter()
        .find(|model| model.id == "gpt-6-luna")
        .unwrap();
    assert_eq!(luna.efforts, ["low", "medium", "high", "xhigh", "max"]);
}

#[test]
fn registry_builds_codex_adapter_from_context() {
    let dir = TempDir::new().unwrap();
    let context = AdapterContext {
        transmit_deadline: WAIT,
        ready_deadline: WAIT,
        exec_dir: dir.path().into(),
        claude_code: None,
        codex: Some(CodexConfig::default()),
        opencode: None,
        pi: None,
        delegate_mcp_servers: Vec::new(),
    };
    let adapter = adapter::registry_with("codex", &context).expect("Codex registered");
    let capabilities = adapter.capabilities();
    assert!(matches!(
        capabilities.streaming,
        adapter::Support::Supported
    ));
    assert!(matches!(capabilities.resume, adapter::Support::Supported));
    assert!(matches!(
        capabilities.interrupt,
        adapter::Support::Supported
    ));
    assert!(matches!(
        capabilities.approvals,
        adapter::Support::Supported
    ));
    assert!(matches!(
        capabilities.questions,
        adapter::Support::Supported
    ));
    assert!(matches!(
        capabilities.background_work,
        adapter::Support::Supported
    ));
    assert!(capabilities.interrupt_keeps_process);
    assert!(adapter::known_harness("codex"));
    assert!(!adapter::known_harness("unknown"));
    assert!(
        adapter::registry_with(
            "codex",
            &AdapterContext {
                transmit_deadline: WAIT,
                ready_deadline: WAIT,
                exec_dir: dir.path().into(),
                claude_code: None,
                codex: None,
                opencode: None,
                pi: None,
                delegate_mcp_servers: Vec::new(),
            }
        )
        .is_none()
    );
    let spec = toml::toml! {
        execution_id = (Uuid::now_v7().to_string())
        generation = 1
        conversation_id = (Uuid::now_v7().to_string())
        protocol_version = 1
        codex = { executable = "/usr/bin/codex" }
    };
    let decoded: canterlot_worker::supervisor::SupervisorSpec = spec.try_into().unwrap();
    assert_eq!(
        decoded.codex.unwrap().executable,
        PathBuf::from("/usr/bin/codex")
    );
}

#[tokio::test]
async fn replay_three_turns_end_to_end() {
    let mut fake = Fake::new(evidence_slice("multi_input", 1, 67));
    let native = fake.start().await;
    assert_eq!(native, "01a171c0-91c8-77d2-b6c0-c8cc9258f157");
    for expected in ["OK1", "OK2", "ALPHA"] {
        let (id, events) = fake.send("say it").await;
        assert!(Fake::final_text(&events).contains(expected), "{events:?}");
        let usage: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::RunFinished { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), 1);
        assert!(!usage[0].is_empty(), "per-turn usage for {id}");
        assert!(matches!(
            fake.event().await,
            AdapterEvent::Phase {
                phase: adapter::Phase::AwaitingInput,
                ..
            }
        ));
    }
    // Строгий FIFO: три разных хода по порядку.
    let methods = fake.stdin_methods();
    assert_eq!(methods.iter().filter(|m| *m == "turn/start").count(), 3);
    fake.close().await;
}

#[tokio::test]
async fn replay_permissions_end_to_end() {
    let mut fake = Fake::new(evidence_slice("permissions", 1, 55));
    fake.start().await;
    let id = fake.start_turn("do it").await;
    // Запрос на команду открыт.
    let mut events = vec![];
    let request_id = loop {
        let event = fake.event().await;
        match &event {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } if kind == "permission" => break request_id.clone(),
            AdapterEvent::RunFinished { .. } => panic!("request never opened in {events:?}"),
            _ => events.push(event),
        }
    };
    let proof = fake.decide(&request_id, &allow()).await;
    assert_eq!(proof["request_id"], request_id);
    assert_eq!(proof["decision_kind"], "allow");
    // Правка отклонена зондом: финал со статусом, ход продолжается.
    let rest = fake.finish(id).await;
    events.extend(rest);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary.contains("declined")
    )));
    assert!(Fake::final_text(&events).contains("DONE"));
    fake.close().await;
}

fn tool_starts(events: &[AdapterEvent]) -> Vec<(Option<String>, Option<String>)> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                tool_name,
                approved_by,
                ..
            } => Some((tool_name.clone(), approved_by.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn owner_decided_commands_carry_no_cli_policy_mark() {
    // Запись: команда и правка файла, обе через запрос владельцу.
    let mut fake = Fake::new(evidence_slice("permissions", 1, 55));
    fake.start().await;
    let id = fake.start_turn("do it").await;
    let mut events = vec![];
    let request_id = loop {
        let event = fake.event().await;
        match &event {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } if kind == "permission" => break request_id.clone(),
            _ => events.push(event),
        }
    };
    fake.decide(&request_id, &allow()).await;
    events.extend(fake.finish(id).await);
    let starts = tool_starts(&events);
    assert!(starts.len() >= 2, "{starts:?}");
    assert!(
        starts.iter().all(|(_, mark)| mark.is_none()),
        "approved or declined by the owner, not by CLI policy: {starts:?}"
    );
    fake.close().await;
}

fn note(method: &str, params: Value) -> String {
    w_out(json!({"method": method, "params": params}))
}

fn command_item(id: &str, status: &str, output: Option<&str>) -> Value {
    json!({"id": id, "type": "commandExecution", "command": "/bin/bash -lc 'ls'",
        "commandActions": [{"command": "ls", "type": "unknown"}], "cwd": "/tmp",
        "status": status, "aggregatedOutput": output, "exitCode": output.map(|_| 0)})
}

fn tool_turn(body: Vec<String>) -> Vec<String> {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.extend(body);
    lines.push(note(
        "turn/completed",
        json!({"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "completed", "items": []}}),
    ));
    lines
}

fn started(item: Value) -> String {
    note(
        "item/started",
        json!({"threadId": "thread-mini", "turnId": "turn-1", "item": item}),
    )
}

fn completed(item: Value) -> String {
    note(
        "item/completed",
        json!({"threadId": "thread-mini", "turnId": "turn-1", "completedAtMs": 1, "item": item}),
    )
}

#[tokio::test]
async fn codex_checklist_roundtrip_on_start_and_resume_needs_todo_capability() {
    use adapter::TodoStatus::{Cancelled, Completed, InProgress, Pending};
    for (resume, enabled) in [(false, true), (true, true), (true, false)] {
        let mut lines = if resume {
            mc_resume_handshake("thread-mini", "synthetic.jsonl")
        } else {
            handshake("thread-mini")
        };
        lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
        lines.push(w("todo", json!(enabled)));
        lines.push(turn_end("thread-mini", "turn-1", "completed"));
        let mut fake = Fake::new(lines);
        fake.spec.permission_mode = "read_only".into();
        if resume {
            fake.spec.native_conversation_id = Some("thread-mini".into());
            fake.spec.generation = 2;
        }
        fake.adapter.set_todo_capability(enabled);
        // Письмо в сокет может обогнать чтение turn/start из stdout.
        let ready = tokio::net::UnixListener::bind(fake.dir.path().join("turn.sock")).unwrap();
        fake.start().await;
        let command = fake.start_turn("check").await;
        drop(
            tokio::time::timeout(WAIT, ready.accept())
                .await
                .unwrap()
                .unwrap(),
        );
        let events = fake.finish(command).await;
        fake.close().await;
        assert_eq!(fake.stdin_log().contains("todo_write"), enabled);
        let mut updates = Vec::new();
        for event in &events {
            match event {
                AdapterEvent::TodoUpdated { lane, items } => {
                    assert!(lane.is_none());
                    updates.push(
                        items
                            .iter()
                            .map(|i| (i.text.as_str(), i.status))
                            .collect::<Vec<_>>(),
                    );
                }
                AdapterEvent::AgentCall { .. } => panic!("local tool reached the hub"),
                AdapterEvent::BlockFinal { text, .. } => {
                    assert!(!text.contains("CANARY"));
                    assert!(!text.contains("Checklist validated"));
                    assert!(!text.contains("todos"));
                }
                _ => {}
            }
        }
        if enabled {
            assert_eq!(
                updates,
                vec![
                    vec![("one", InProgress)],
                    vec![("native", Pending)],
                    vec![("one", Completed), ("two", Cancelled)],
                    vec![]
                ]
            );
        } else {
            assert!(updates.is_empty());
        }
    }
}

// Вывод команды и результат MCP приходят в завершённом элементе целиком, без потоковых
// дельт. Финал крупнее порога хаб собирает только из дельт, поэтому адаптер отдаёт полный
// текст, а режет его на дельты супервизор (см. `supervisor.rs`).
#[tokio::test]
async fn large_codex_results_arrive_whole_in_one_final_without_deltas() {
    let output = "вывод команды\n".repeat(8 * 1024);
    let reply = "ответ сервера: всё в порядке\n".repeat(8 * 1024);
    assert!(output.len() > canterlot_proto::limits::BLOCK_FINAL_INLINE_MAX_BYTES);
    assert!(reply.len() > canterlot_proto::limits::BLOCK_FINAL_INLINE_MAX_BYTES);
    let mcp = |status: &str| {
        json!({"id": "mcp-1", "type": "mcpToolCall", "server": "s", "tool": "t",
            "arguments": {}, "status": status,
            "result": {"content": [{"type": "text", "text": reply}]}})
    };
    let mut fake = Fake::new(tool_turn(vec![
        started(command_item("exec-1", "inProgress", None)),
        completed(command_item("exec-1", "completed", Some(&output))),
        started(mcp("inProgress")),
        completed(mcp("completed")),
    ]));
    fake.start().await;
    let (_, events) = fake.send("go").await;
    let results: Vec<(uuid::Uuid, &str)> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockFinal { block_id, text, .. }
                if text.len() > canterlot_proto::limits::BLOCK_FINAL_INLINE_MAX_BYTES =>
            {
                Some((*block_id, text.as_str()))
            }
            _ => None,
        })
        .collect();
    let texts: Vec<&str> = results.iter().map(|(_, text)| *text).collect();
    assert_eq!(texts, [output.as_str(), reply.as_str()]);
    for (block, _) in &results {
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AdapterEvent::BlockDelta { block_id, .. } if block_id == block
            )),
            "the result has no deltas: {events:?}"
        );
    }
    fake.close().await;
}

#[tokio::test]
async fn silent_command_shows_at_once_when_no_cli_mark_is_possible() {
    let mut lines = handshake("thread-mini");
    let policy = json!({"id": 3, "result": {
        "approvalPolicy": "never", "model": "gpt-6-luna",
        "sandbox": {"type": "dangerFullAccess"}, "instructionSources": [],
        "thread": {"id": "thread-mini", "model": "gpt-6-luna", "cliVersion": "0.164.0"}}});
    lines[8] = w_out(policy);
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(started(command_item("exec-1", "inProgress", None)));
    // Команда ещё идёт: завершения нет, а блок уже должен быть виден.
    lines.push(w_in(11, "turn/interrupt", json!({})));
    let mut fake = Fake::new(lines);
    fake.start().await;
    fake.start_turn("run").await;
    let mut seen = vec![];
    let shown = loop {
        match tokio::time::timeout(Duration::from_secs(2), fake.adapter.next_event()).await {
            Ok(event @ AdapterEvent::BlockStarted { .. }) => break Some(event),
            Ok(event) => seen.push(event),
            Err(_) => break None,
        }
    };
    assert!(shown.is_some(), "the block is hidden: {seen:?}");
    fake.close().await;
}

#[tokio::test]
async fn tool_blocks_stream_live_and_only_unrequested_commands_get_the_cli_mark() {
    let mcp = |status: &str| {
        json!({"id": "mcp-1", "type": "mcpToolCall", "server": "s", "tool": "t",
            "arguments": {}, "status": status,
            "result": {"content": [{"type": "text", "text": "r"}]}})
    };
    let image = json!({"id": "img-1", "type": "imageView", "path": "/tmp/pic.png"});
    let message = |text: &str| json!({"id": "a-1", "type": "agentMessage", "text": text});
    let mut fake = Fake::new(tool_turn(vec![
        started(command_item("exec-y", "inProgress", None)),
        started(mcp("inProgress")),
        note(
            "item/commandExecution/outputDelta",
            json!({"threadId": "thread-mini", "turnId": "turn-1", "itemId": "exec-y", "delta": "tick "}),
        ),
        completed(command_item("exec-y", "completed", Some("tick "))),
        completed(mcp("completed")),
        started(image.clone()),
        started(message("")),
        completed(message("DONE")),
        completed(image),
    ]));
    fake.start().await;
    let (_, events) = fake.send("go").await;
    // Каждое событие блока идёт после его BlockStarted: дельты и Media не теряются.
    let mut seen = std::collections::HashSet::new();
    for (index, event) in events.iter().enumerate() {
        match event {
            AdapterEvent::BlockStarted { block_id, .. } => {
                seen.insert(*block_id);
            }
            AdapterEvent::BlockDelta { block_id, .. }
            | AdapterEvent::BlockFinal { block_id, .. }
            | AdapterEvent::Media { block_id, .. } => assert!(
                seen.contains(block_id),
                "event {index} before its block start: {events:?}"
            ),
            _ => {}
        }
    }
    let position = |name: &str| {
        events.iter().position(|event| {
            matches!(event, AdapterEvent::BlockStarted { tool_name: Some(tool), .. } if tool == name)
        })
    };
    let image_at = position("view_image").expect("image block");
    let message_at = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AdapterEvent::BlockStarted {
                    kind: BlockKind::Text,
                    ..
                }
            )
        })
        .expect("message block");
    assert!(image_at < message_at, "image block not delayed: {events:?}");
    let starts = tool_starts(&events);
    for (tool, mark) in &starts {
        let expected = (tool.as_deref() == Some("shell")).then(|| "cli_policy".to_owned());
        assert_eq!(mark, &expected, "{tool:?}: {starts:?}");
    }
    fake.close().await;
}

#[tokio::test]
async fn generated_image_arrives_on_its_block_before_the_final() {
    let generation = |status: &str, saved: Option<&str>| {
        json!({"id": "img-gen", "type": "imageGeneration", "status": status,
            "savedPath": saved, "fileId": "file_1", "result": "",
            "revisedPrompt": "рыжий кот на подоконнике"})
    };
    let mut fake = Fake::new(tool_turn(vec![
        started(generation("inProgress", None)),
        completed(generation("completed", Some("/tmp/codex/cat.png"))),
    ]));
    fake.start().await;
    let (_, events) = fake.send("go").await;
    let block = events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::ToolCall,
                tool_name,
                summary,
                ..
            } if tool_name.as_deref() == Some("image_generation") => {
                Some((*block_id, summary.clone()))
            }
            _ => None,
        })
        .expect("image_generation block");
    assert_eq!(block.1.as_deref(), Some("рыжий кот на подоконнике"));
    let media_at = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AdapterEvent::Media { block_id, source }
                    if *block_id == block.0
                        && matches!(source, adapter::MediaSource::Path(path) if path == Path::new("/tmp/codex/cat.png"))
            )
        })
        .expect("the generated image reaches the feed");
    let final_at = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AdapterEvent::BlockFinal { block_id, .. } if *block_id == block.0
            )
        })
        .expect("final of the block");
    assert!(media_at < final_at, "media after final: {events:?}");
    fake.close().await;
}

#[tokio::test]
async fn settings_update_sandbox_policy_reaches_the_cli_mark() {
    let mut fake = Fake::new(tool_turn(vec![
        note(
            "thread/settings/updated",
            json!({"threadId": "thread-mini", "threadSettings": {
                "approvalPolicy": "on-request",
                "sandboxPolicy": {"type": "dangerFullAccess"}}}),
        ),
        started(command_item("exec-z", "inProgress", None)),
        completed(command_item("exec-z", "completed", Some("ok"))),
    ]));
    fake.start().await;
    let (_, events) = fake.send("go").await;
    let starts = tool_starts(&events);
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert_eq!(
        starts[0].1, None,
        "full access is not a CLI-policy approval"
    );
    fake.close().await;
}

#[tokio::test]
async fn child_thread_settings_update_keeps_the_main_thread_policy() {
    let mut fake = Fake::new(tool_turn(vec![
        note(
            "thread/settings/updated",
            json!({"threadId": "thread-child", "threadSettings": {
                "approvalPolicy": "never",
                "sandboxPolicy": {"type": "dangerFullAccess"}}}),
        ),
        started(command_item("exec-c", "inProgress", None)),
        completed(command_item("exec-c", "completed", Some("ok"))),
    ]));
    fake.start().await;
    let (_, events) = fake.send("go").await;
    let starts = tool_starts(&events);
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert_eq!(
        starts[0].1.as_deref(),
        Some("cli_policy"),
        "subagent settings do not replace the main thread policy"
    );
    fake.close().await;
}

#[tokio::test]
async fn replay_question_end_to_end() {
    let mut fake = Fake::new(evidence_slice("question_default_mode", 1, 41));
    fake.start().await;
    let id = fake.start_turn("ask me").await;
    let mut events = vec![];
    let request_id = loop {
        let event = fake.event().await;
        match &event {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } if kind == "question" => break request_id.clone(),
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => events.push(event),
        }
    };
    let mut answers = std::collections::BTreeMap::new();
    answers.insert(
        "color_preference".to_owned(),
        canterlot_proto::requests::AnswerValue::Single("Blue".to_owned()),
    );
    let proof = fake
        .decide(&request_id, &DecisionPayload::Question { answers })
        .await;
    assert_eq!(proof["decision_kind"], "answer");
    let rest = fake.finish(id).await;
    events.extend(rest);
    assert!(Fake::final_text(&events).contains("BLUE"));
    fake.close().await;
}

fn mc_thread_result(thread: &str, model: &str, rollout: Option<&str>) -> Value {
    let mut thread =
        json!({"id": thread, "model": model, "cliVersion": "0.177.4", "forkedFromId": null});
    if let Some(rollout) = rollout {
        thread["path"] = json!(rollout);
    }
    json!({
        "approvalPolicy": "on-request",
        "model": model,
        "sandbox": {"networkAccess": false, "type": "readOnly"},
        "instructionSources": [],
        "thread": thread,
    })
}

fn mc_initialize_result() -> Value {
    json!({
        "codexHome": "/h",
        "platformFamily": "unix",
        "platformOs": "linux",
        "userAgent": "canterlot/0.177.4 (synthetic)",
    })
}

fn mc_handshake(thread: &str) -> Vec<String> {
    let mut lines = handshake(thread);
    lines[1] = w_out(json!({"id": 0, "result": mc_initialize_result()}));
    lines[8] = w_out(json!({"id": 3, "result": mc_thread_result(thread, "gpt-6-luna", None)}));
    lines
}

fn mc_resume_handshake(thread: &str, rollout: &str) -> Vec<String> {
    vec![
        w_in(0, "initialize", json!({"clientInfo": {"name": "t"}})),
        w_out(json!({"id": 0, "result": mc_initialize_result()})),
        w_in_notification("initialized"),
        w_in(1, "account/read", json!({"refreshToken": false})),
        w_out(
            json!({"id": 1, "result": {"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true}}),
        ),
        w_in(2, "config/read", json!({})),
        w_out(json!({"id": 2, "result": "<omitted: test>"})),
        w_in(3, "thread/resume", json!({})),
        w_out(json!({"id": 3, "result": mc_thread_result(thread, "gpt-6-luna", Some(rollout))})),
    ]
}

fn create_mc_rollout(root: &Path, thread: &str) -> String {
    let sessions = root.join("owner-home/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let rollout = sessions.join(format!("rollout-{thread}.jsonl"));
    std::fs::write(&rollout, b"{}").unwrap();
    rollout.to_string_lossy().into_owned()
}

fn rewrite_mc_thread_path(root: &Path, name: &str, thread: &str, rollout: &str) {
    let evidence = root.join(name);
    let text = std::fs::read_to_string(&evidence).unwrap_or_default();
    let lines: Vec<String> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|mut wrapper| {
            if wrapper["dir"] == "out"
                && wrapper["data"]["id"] == 3
                && wrapper["data"]["result"]["thread"]["id"] == thread
            {
                wrapper["data"]["result"]["thread"]["path"] = json!(rollout);
            }
            wrapper.to_string()
        })
        .collect();
    std::fs::write(&evidence, lines.join("\n") + "\n").unwrap();
}

fn with_mc_rollout(fake: Fake, thread: &str) -> Fake {
    let rollout = create_mc_rollout(fake.dir.path(), thread);
    rewrite_mc_thread_path(fake.dir.path(), "evidence.jsonl", thread, &rollout);
    fake
}

fn patch_mc_initialize_version(fake: &Fake, version: &str) {
    let evidence = fake.dir.path().join("evidence.jsonl");
    let text = std::fs::read_to_string(&evidence).unwrap_or_default();
    let lines: Vec<String> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|mut wrapper| {
            if wrapper["dir"] == "out" && wrapper["data"]["id"] == 0 {
                wrapper["data"]["result"]["userAgent"] =
                    json!(format!("canterlot/{version} (synthetic)"));
            }
            wrapper.to_string()
        })
        .collect();
    write_lines(&fake.dir, "evidence.jsonl", &lines);
}

fn mc_version(dir: &TempDir) {
    std::fs::write(dir.path().join("version"), "codex-cli 0.177.4").unwrap();
}

fn mc_args() -> Value {
    json!({
        "question": "Pick?",
        "options": [
            {"id": "alpha", "label": "Alpha"},
            {"id": "beta", "label": "Beta"},
            {"id": "gamma", "label": "Gamma"},
        ],
    })
}

fn mc_started(thread: &str, turn: &str, call_id: &str, arguments: &Value) -> String {
    note(
        "item/started",
        json!({
            "threadId": thread,
            "turnId": turn,
            "item": {
                "type": "dynamicToolCall",
                "id": call_id,
                "namespace": null,
                "tool": "canterlot_ask_multiple_choice",
                "arguments": arguments,
                "status": "inProgress",
                "contentItems": null,
                "success": null,
            },
        }),
    )
}

fn mc_request_with_id(
    id: i64,
    thread: &str,
    turn: &str,
    call_id: &str,
    arguments: &Value,
) -> Value {
    json!({
        "id": id,
        "method": "item/tool/call",
        "params": {
            "supportedResultFormat": "structuredContent",
            "threadId": thread,
            "turnId": turn,
            "callId": call_id,
            "namespace": null,
            "tool": "canterlot_ask_multiple_choice",
            "arguments": arguments,
        },
    })
}

fn mc_request(thread: &str, turn: &str, call_id: &str, arguments: &Value) -> Value {
    mc_request_with_id(0, thread, turn, call_id, arguments)
}

fn mc_completed(
    thread: &str,
    turn: &str,
    call_id: &str,
    arguments: &Value,
    text: &str,
    status: &str,
    success: bool,
) -> String {
    note(
        "item/completed",
        json!({
            "threadId": thread,
            "turnId": turn,
            "item": {
                "type": "dynamicToolCall",
                "id": call_id,
                "namespace": null,
                "tool": "canterlot_ask_multiple_choice",
                "arguments": arguments,
                "status": status,
                "success": success,
                "contentItems": [{"type": "inputText", "text": text}],
            },
        }),
    )
}

fn mc_question(labels: &[&str]) -> DecisionPayload {
    DecisionPayload::Question {
        answers: std::collections::BTreeMap::from([(
            "q0".to_owned(),
            canterlot_proto::requests::AnswerValue::Multiple(
                labels.iter().map(|s| (*s).to_owned()).collect(),
            ),
        )]),
    }
}

async fn transmit_direct(fake: &mut Fake, text: &str, direct: bool) -> (Uuid, TransmitOutcome) {
    let t = fake.tx(text);
    let id = t.command_id;
    fake.adapter.set_direct_owner_input(id, direct);
    let outcome = tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap();
    (id, outcome)
}

#[tokio::test]
async fn codex_multiple_choice_fresh_root_answer_has_completion_proof() {
    for version in ["0.177.4", "0.180.0"] {
        check_fresh_root_answer(version).await;
    }
}

async fn check_fresh_root_answer(version: &str) {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    for line in &mut lines {
        *line = line.replace("0.177.4", version);
    }
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["gamma", "alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"gamma\",\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    std::fs::write(
        fake.dir.path().join("version"),
        format!("codex-cli {version}"),
    )
    .unwrap();
    let conversation = Uuid::now_v7();
    fake.adapter.set_multiple_choice_scope(conversation, true);
    fake.start().await;
    let entries = stdin_entries(&fake.dir);
    let start = entries
        .iter()
        .find(|entry| entry["method"] == "thread/start")
        .expect("thread/start");
    let tools = &start["params"]["dynamicTools"];
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["name"], "canterlot_ask_multiple_choice");
    assert_eq!(tools.as_array().map(Vec::len), Some(1));
    let (id, outcome) = transmit_direct(&mut fake, "ask me", true).await;
    match outcome {
        TransmitOutcome::Accepted(proof) => assert_eq!(proof.kind, "codex_user_message_item"),
        other => panic!("delivery: {other:?}"),
    }
    let mut events = vec![];
    let (request_id, payload) = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened {
                request_id,
                kind,
                payload,
            } if kind == "question" => break (request_id, payload),
            AdapterEvent::RunFinished { .. } => panic!("dynamic question never opened"),
            event => events.push(event),
        }
    };
    assert!(request_id.starts_with("dyn-"));
    assert_eq!(payload["questions"][0]["id"], "q0");
    assert_eq!(payload["questions"][0]["multi_select"], true);
    assert_eq!(payload["questions"][0]["allow_custom"], false);
    assert_eq!(
        payload["questions"][0]["header"],
        "Ответ сохранится в истории и может попасть в ветку. Не передавайте секреты"
    );
    assert!(payload["questions"][0].get("notice").is_none());
    let opening_phase = fake.event().await;
    assert!(
        matches!(
            opening_phase,
            AdapterEvent::Phase {
                phase: Phase::AwaitingAnswer,
                ..
            }
        ),
        "dynamic card opens with its wait phase: {opening_phase:?}"
    );
    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Gamma", "Alpha"])),
    )
    .await
    .unwrap();
    match outcome {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed");
            assert_eq!(proof.payload["decision_kind"], "answer");
            assert_eq!(proof.payload["item_status"], "completed");
            let debug = format!("{proof:?}");
            assert!(!debug.contains("Gamma") && !debug.contains("Alpha"));
        }
        other => panic!("decision: {other:?}"),
    }
    let phase = fake.event().await;
    assert!(
        matches!(
            phase,
            AdapterEvent::Phase { ref phase, .. }
                if !matches!(phase, Phase::AwaitingAnswer | Phase::AwaitingPermission)
        ),
        "successful dynamic completion must publish a non-wait phase before the next notification: {phase:?}"
    );
    events.push(phase);
    events.extend(fake.finish(id).await);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                tool_name: Some(name),
                ..
            } if name == "canterlot_ask_multiple_choice"
        )),
        "raw dynamic tool card leaked: {events:?}"
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(
        replies[0]["result"],
        json!({"success": true, "structuredContent": {"selected": ["gamma", "alpha"]}})
    );
    assert!(!log.contains("Pick?"));
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_live_initialize_version_blocks_extension_despite_launcher_probe() {
    let lines = mc_handshake("thread-mc");
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    patch_mc_initialize_version(&fake, "0.177.3");
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let entries = stdin_entries(&fake.dir);
    let start = entries
        .iter()
        .find(|entry| entry["method"] == "thread/start")
        .expect("thread/start");
    assert!(
        start["params"].get("dynamicTools").is_none(),
        "cached launcher 0.177.4 must not override live process 0.177.3"
    );
    assert!(
        !fake
            .dir
            .path()
            .join("codex-home-multiple-choice/thread-mc.json")
            .exists()
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_fresh_without_rollout_evidence_keeps_ordinary_start() {
    let lines = mc_handshake("thread-mc");
    let mut fake = Fake::with_home(lines);
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    assert!(
        !fake
            .dir
            .path()
            .join("codex-home-multiple-choice/thread-mc.json")
            .exists(),
        "missing returned rollout path must fail closed before writing a marker"
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_conflict_after_answer_write_is_undetermined() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(w_out(json!({
        "id": 0,
        "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mc", "turnId": "turn-1", "itemId": "exec-conflict",
            "command": "ls", "cwd": "/tmp"},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Undetermined => {}
        other => panic!("conflict after answer write must be undetermined: {other:?}"),
    }
    let _ = fake.finish(id).await;
    let log = fake.stdin_log();
    assert_eq!(
        replies_with_id(&log, &json!(0)).len(),
        1,
        "no duplicate reply on conflicting id: {log}"
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_attempt_two_fresh_turn_is_eligible_on_timely_reply() {
    let command = Uuid::now_v7();
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "thread/turns/list", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"data": [], "nextCursor": null}}),
    ));
    lines.extend(turn_exchange(11, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let retry = Transmission {
        command_id: command,
        attempt: 2,
        text: "ask".into(),
        files: vec![],
        settings: None,
    };
    fake.adapter.set_direct_owner_input(command, true);
    assert!(matches!(
        tokio::time::timeout(WAIT, fake.adapter.transmit(&retry, &fake.group))
            .await
            .unwrap(),
        TransmitOutcome::Accepted(_)
    ));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("attempt-2 fresh turn never opened card"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed")
        }
        other => panic!("attempt-2 timely decision: {other:?}"),
    }
    let _ = fake.finish(command).await;
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_attempt_two_fresh_turn_is_eligible_on_late_reply() {
    let command = Uuid::now_v7();
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "thread/turns/list", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"data": [], "nextCursor": null}}),
    ));
    lines.push(w_in(11, "turn/start", json!({})));
    lines.push(w("sleep", json!(350)));
    lines.push(w_out(
        json!({"id": 11, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(turn_started("thread-mc", "turn-1"));
    lines.push(note(
        "item/started",
        json!({"threadId": "thread-mc", "turnId": "turn-1",
            "item": {"id": "u-a", "type": "userMessage", "clientId": "x", "content": []}}),
    ));
    lines.push(note(
        "item/completed",
        json!({"threadId": "thread-mc", "turnId": "turn-1", "completedAtMs": 1,
            "item": {"id": "u-a", "type": "userMessage", "clientId": "x", "content": []}}),
    ));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(
        Fake::with_home_deadline(lines, Duration::from_millis(150)),
        "thread-mc",
    );
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let retry = Transmission {
        command_id: command,
        attempt: 2,
        text: "ask".into(),
        files: vec![],
        settings: None,
    };
    fake.adapter.set_direct_owner_input(command, true);
    let outcome = tokio::time::timeout(WAIT, fake.adapter.transmit(&retry, &fake.group))
        .await
        .unwrap();
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "late reply is observed after the transmit deadline: {outcome:?}"
    );
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("late attempt-2 turn never opened card"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed")
        }
        other => panic!("attempt-2 late decision: {other:?}"),
    }
    let _ = fake.finish(command).await;
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_malformed_matching_call_is_tombstoned() {
    let args = mc_args();
    let mut malformed = mc_request("thread-mc", "turn-1", "call_1", &args);
    malformed["params"]["supportedResultFormat"] = json!("contentItems");
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(malformed));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    let mut corrected = mc_request("thread-mc", "turn-1", "call_1", &args);
    corrected["id"] = json!(1);
    lines.push(w_out(corrected));
    lines.push(w_await(json!({
        "id": 1,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. })),
        "malformed start pair must not resurrect on corrected RPC: {events:?}"
    );
    let log = fake.stdin_log();
    assert_eq!(replies_with_id(&log, &json!(0)).len(), 1);
    assert_eq!(replies_with_id(&log, &json!(1)).len(), 1);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_terminal_before_rpc_tombstones_pair() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "cancelled",
        "failed",
        false,
    ));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_foreign_child_item_does_not_remove_root_live() {
    let args = mc_args();
    let mut foreign = mc_request("thread-child", "turn-child", "call_1", &args);
    foreign["id"] = json!(5);
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(mc_started("thread-child", "turn-child", "call_1", &args));
    lines.push(w_out(foreign));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("foreign child removed root live"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed")
        }
        other => panic!("root decision: {other:?}"),
    }
    let _ = fake.finish(id).await;
    let log = fake.stdin_log();
    assert_eq!(replies_with_id(&log, &json!(5)).len(), 1);
    assert_eq!(replies_with_id(&log, &json!(0)).len(), 1);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_missing_namespace_completion_is_not_proof() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    let mut completed: Value = serde_json::from_str(&mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ))
    .unwrap();
    completed["data"]["params"]["item"]
        .as_object_mut()
        .unwrap()
        .remove("namespace");
    lines.push(completed.to_string());
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Undetermined => {}
        other => panic!("missing namespace must not prove completion: {other:?}"),
    }
    let _ = fake.finish(id).await;
    let log = fake.stdin_log();
    assert_eq!(replies_with_id(&log, &json!(0)).len(), 1);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_foreign_dynamic_tool_frame_never_reaches_generic_blocks() {
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(note(
        "item/started",
        json!({
            "threadId": "thread-mc",
            "turnId": "turn-1",
            "item": {"type": "dynamicToolCall", "id": "foreign-1", "namespace": null,
                "tool": "other_tool", "arguments": {"x": 1}, "status": "inProgress",
                "contentItems": null, "success": null},
        }),
    ));
    lines.push(note(
        "item/completed",
        json!({
            "threadId": "thread-mc",
            "turnId": "turn-1",
            "item": {"type": "dynamicToolCall", "id": "foreign-1", "namespace": null,
                "tool": "other_tool", "arguments": {"x": 1}, "status": "completed",
                "success": true, "contentItems": [{"type": "inputText", "text": "{\"selected\":[\"alpha\"]}"}]},
        }),
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = Fake::with_home(lines);
    mc_version(&fake.dir);
    fake.start().await;
    let (_, events) = fake.send("go").await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                ..
            }
        )),
        "dynamicToolCall frame leaked into generic tool card: {events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_contradictory_adopted_turn_is_undetermined() {
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(note(
        "turn/started",
        json!({"threadId": "thread-mc", "turn": {"id": "turn-A", "status": "inProgress", "items": []}}),
    ));
    lines.push(note(
        "item/started",
        json!({"threadId": "thread-mc", "turnId": "turn-A",
            "item": {"id": "u-a", "type": "userMessage", "clientId": "x", "content": []}}),
    ));
    lines.push(note(
        "item/completed",
        json!({"threadId": "thread-mc", "turnId": "turn-A", "completedAtMs": 1,
            "item": {"id": "u-a", "type": "userMessage", "clientId": "x", "content": []}}),
    ));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-B", "status": "inProgress"}}}),
    ));
    lines.push(turn_end("thread-mc", "turn-A", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "adopted A answered with B must withhold: {outcome:?}"
    );
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_success_keeps_concurrent_native_permission_wait() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_out(json!({
        "id": 1,
        "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mc", "turnId": "turn-1", "itemId": "exec-1",
            "command": "ls", "cwd": "/tmp"},
    })));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let mut question = None;
    let mut permission = None;
    while question.is_none() || permission.is_none() {
        match fake.event().await {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } => {
                if kind == "question" {
                    question = Some(request_id);
                } else if kind == "permission" {
                    permission = Some(request_id);
                }
            }
            AdapterEvent::RunFinished { .. } => panic!("cards never opened"),
            _ => {}
        }
    }
    let question_id = question.unwrap();
    let permission_id = permission.unwrap();
    let open_phase = fake.event().await;
    assert!(
        matches!(
            open_phase,
            AdapterEvent::Phase {
                phase: Phase::AwaitingPermission,
                ..
            }
        ),
        "native permission card must own the wait before the dynamic answer: {open_phase:?}"
    );
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&question_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(_) => {}
        other => panic!("dynamic decision: {other:?}"),
    }
    let phase = fake.event().await;
    assert!(
        matches!(
            phase,
            AdapterEvent::Phase {
                phase: Phase::AwaitingPermission,
                ..
            }
        ),
        "remaining native permission wait must survive dynamic success: {phase:?}"
    );
    let _ = permission_id;
    let _ = fake.finish(id).await;
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_preanswer_refusal_publishes_exit_phase() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice question was closed."},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "cancelled",
        "failed",
        false,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    let opening_phase = fake.event().await;
    assert!(matches!(
        opening_phase,
        AdapterEvent::Phase {
            phase: Phase::AwaitingAnswer,
            ..
        }
    ));
    tokio::time::timeout(WAIT, fake.adapter.refuse_request(&request_id, "withdrawn"))
        .await
        .unwrap();
    let phase = fake.event().await;
    assert!(
        matches!(
            phase,
            AdapterEvent::Phase { ref phase, .. }
                if !matches!(phase, Phase::AwaitingAnswer | Phase::AwaitingPermission)
        ),
        "refusal must publish a non-wait phase before the next notification: {phase:?}"
    );
    let _ = fake.finish(id).await;
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_matching_early_adoption_confirms_the_turn() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(turn_started("thread-mc", "turn-A"));
    lines.extend(user_message("thread-mc", "turn-A"));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-A", "status": "inProgress"}}}),
    ));
    lines.push(mc_started("thread-mc", "turn-A", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-A", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-A",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-A", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "matching early adoption must prove the direct turn: {outcome:?}"
    );
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed")
        }
        other => panic!("matching adoption decision: {other:?}"),
    }
    let _ = fake.finish(id).await;
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_adopted_only_turn_never_confirms_direct_input() {
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(turn_started("thread-mc", "turn-A"));
    lines.push(turn_end("thread-mc", "turn-A", "completed"));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-A", "status": "inProgress"}}}),
    ));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "a turn that only existed by early adoption and already ended cannot confirm: {outcome:?}"
    );
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_autonomous_continuation_does_not_inherit_direct_turn() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    lines.push(turn_started("thread-mc", "turn-2"));
    lines.push(mc_started("thread-mc", "turn-2", "call_2", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-2", "call_2", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-2", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let mut events = Vec::new();
    loop {
        events.push(fake.event().await);
        let runs = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == id
                )
            })
            .count();
        if runs >= 2 {
            break;
        }
    }
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. })),
        "autonomous turn must not reuse the direct turn confirmation: {events:?}"
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_same_path_store_replacement_blocks_use() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    assert!(
        fake.dir
            .path()
            .join("codex-home-multiple-choice/thread-mc.json")
            .is_file()
    );
    let owner = fake.dir.path().join("owner-home");
    let sessions = owner.join("sessions");
    let old = owner.join("sessions-old");
    std::fs::rename(&sessions, &old).unwrap();
    std::fs::create_dir(&sessions).unwrap();
    std::fs::write(sessions.join("rollout-thread-mc.jsonl"), b"{}").unwrap();
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_symlink_retarget_blocks_use() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let owner = fake.dir.path().join("owner-home");
    let sessions = owner.join("sessions");
    let old = owner.join("sessions-old");
    let alt = owner.join("sessions-alt");
    std::fs::rename(&sessions, &old).unwrap();
    std::fs::create_dir(&alt).unwrap();
    std::fs::write(alt.join("rollout-thread-mc.jsonl"), b"{}").unwrap();
    std::os::unix::fs::symlink(&alt, &sessions).unwrap();
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_late_replay_after_terminal_gets_no_second_reply() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(_) => {}
        other => panic!("late replay decision: {other:?}"),
    }
    let _ = fake.finish(id).await;
    let log = fake.stdin_log();
    assert_eq!(
        replies_with_id(&log, &json!(0)).len(),
        1,
        "late identical call after terminal must not get a second reply: {log}"
    );
    fake.close().await;
}

async fn run_delayed_first_scenario(include_echo: bool) {
    let root = TempDir::new().unwrap();
    let exe = root.path().join("fake-codex");
    fake_exec::write_executable(&exe, REPLAY, 0o700);
    std::os::unix::fs::symlink(repo_fixtures(), root.path().join("fixtures")).unwrap();
    let owner = root.path().join("owner-home");
    std::fs::create_dir_all(&owner).unwrap();
    std::fs::write(owner.join("config.toml"), "model = \"x\"\n").unwrap();
    let codex = CodexConfig {
        executable: exe.clone(),
        home_dir: Some(root.path().join("codex-home")),
        owner_home: Some(owner),
        home_policy: TempDirPolicy::Allow,
        ..Default::default()
    };
    std::fs::write(root.path().join("version"), "codex-cli 0.177.4").unwrap();
    let exec_dir = root.path().join("exec");
    let conversation = Uuid::now_v7();
    let group = TreeContainment::new().unwrap();
    let spec = |native: Option<&str>| StartSpec {
        execution_id: Uuid::now_v7(),
        generation: 1,
        workdir: root.path().into(),
        native_conversation_id: native.map(str::to_owned),
        profile: "codex".into(),
        model: "gpt-6-luna".into(),
        effort: "low".into(),
        permission_mode: "ask".into(),
        instructions: canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        isolate_mcp: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        disable_claude_auto_memory: false,
        fork: None,
    };
    let adapter = |conversation: Uuid| -> Box<dyn Adapter> {
        let mut adapter = canterlot_worker::adapter::codex::CodexAdapter::new(
            codex.clone(),
            exec_dir.clone(),
            WAIT,
        );
        adapter.set_multiple_choice_scope(conversation, true);
        Box::new(adapter)
    };
    let rollout = root
        .path()
        .join("owner-home/sessions/rollout-thread-mc.jsonl");
    let rollout_str = rollout.to_string_lossy().into_owned();
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    if include_echo {
        lines.extend(user_message("thread-mc", "turn-1"));
        lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
        lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
        lines.push(w_await(json!({
            "id": 0,
            "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
        })));
    }
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    write_lines(&root, "evidence.jsonl", &lines);
    rewrite_mc_thread_path(root.path(), "evidence.jsonl", "thread-mc", &rollout_str);
    let mut first = adapter(conversation);
    let started = tokio::time::timeout(WAIT, first.start(&spec(None), &group))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.native_conversation_id, "thread-mc");
    assert!(
        !root
            .path()
            .join("codex-home-multiple-choice/thread-mc.json")
            .exists(),
        "no rollout at thread/start means no marker yet"
    );
    std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    std::fs::write(&rollout, b"{}").unwrap();
    let t = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "delayed".into(),
        files: vec![],
        settings: None,
    };
    let outcome = tokio::time::timeout(WAIT, first.transmit(&t, &group))
        .await
        .unwrap();
    if include_echo {
        assert!(
            matches!(outcome, TransmitOutcome::Accepted(_)),
            "echo proof accepted for delayed non-direct input: {outcome:?}"
        );
    } else {
        assert!(
            matches!(outcome, TransmitOutcome::Undetermined),
            "matching turn end without echo cannot confirm delivery: {outcome:?}"
        );
    }
    let mut saw_question = false;
    loop {
        let event = tokio::time::timeout(WAIT, first.next_event())
            .await
            .unwrap();
        match event {
            AdapterEvent::RequestOpened { kind, .. } if kind == "question" => {
                saw_question = true;
            }
            AdapterEvent::RunFinished {
                input_command_id, ..
            } if input_command_id == t.command_id => break,
            _ => {}
        }
    }
    assert!(!saw_question, "delayed non-direct first input must not ask");
    if include_echo {
        let log = std::fs::read_to_string(root.path().join("stdin.log")).unwrap_or_default();
        let replies = replies_with_id(&log, &json!(0));
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["result"]["success"], false);
    }
    assert!(
        root.path()
            .join("codex-home-multiple-choice/thread-mc.json")
            .is_file(),
        "fresh registration must retry on main echo or completed turn"
    );
    tokio::time::timeout(WAIT, first.close(CloseMode::Graceful, &group))
        .await
        .unwrap()
        .unwrap();

    let _ = std::fs::remove_file(root.path().join("stdin.log"));
    let resume_rollout = std::fs::canonicalize(&rollout)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut resume = mc_resume_handshake("thread-mc", &resume_rollout);
    resume.extend(turn_exchange(20, "thread-mc", "turn-2"));
    resume.push(mc_started("thread-mc", "turn-2", "call_1", &args));
    resume.push(w_out(mc_request_with_id(
        100200,
        "thread-mc",
        "turn-2",
        "call_1",
        &args,
    )));
    resume.push(w_await(json!({
        "id": 100200,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    resume.push(mc_completed(
        "thread-mc",
        "turn-2",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    resume.push(turn_end("thread-mc", "turn-2", "completed"));
    write_lines(&root, "evidence.jsonl", &resume);
    let mut second = adapter(conversation);
    let started = tokio::time::timeout(WAIT, second.start(&spec(Some("thread-mc")), &group))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.native_conversation_id, "thread-mc");
    let t2 = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "direct".into(),
        files: vec![],
        settings: None,
    };
    let command2 = t2.command_id;
    second.set_direct_owner_input(command2, true);
    match tokio::time::timeout(WAIT, second.transmit(&t2, &group))
        .await
        .unwrap()
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("resume direct delivery: {other:?}"),
    }
    let request_id = loop {
        match tokio::time::timeout(WAIT, second.next_event())
            .await
            .unwrap()
        {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } if kind == "question" => break request_id,
            AdapterEvent::RunFinished { .. } => {
                panic!("resumed direct input must open the card")
            }
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        second.deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed")
        }
        other => panic!("resume direct decision: {other:?}"),
    }
    loop {
        match tokio::time::timeout(WAIT, second.next_event())
            .await
            .unwrap()
        {
            AdapterEvent::RunFinished {
                input_command_id, ..
            } if input_command_id == command2 => break,
            _ => {}
        }
    }
    tokio::time::timeout(WAIT, second.close(CloseMode::Graceful, &group))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn codex_multiple_choice_delayed_first_echo_registers_then_resume_direct_succeeds() {
    run_delayed_first_scenario(true).await;
}

#[tokio::test]
async fn codex_multiple_choice_delayed_first_completed_turn_registers_then_resume_direct_succeeds()
{
    run_delayed_first_scenario(false).await;
}

#[tokio::test]
async fn codex_multiple_choice_sixty_five_turns_reuse_call_id_without_process_cliff() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    const TURNS: usize = 65;
    for index in 0..TURNS {
        let turn = format!("turn-{index}");
        lines.extend(turn_exchange(10 + index as i64, "thread-mc", &turn));
        if index + 1 == TURNS {
            // Поздний повтор старой пары не должен воскресать или отравлять
            // текущий ход, даже при совпадающем call id.
            lines.push(mc_started("thread-mc", "turn-0", "call_1", &args));
            lines.push(w_out(mc_request_with_id(
                900000,
                "thread-mc",
                "turn-0",
                "call_1",
                &args,
            )));
            lines.push(w_await(json!({
                "id": 900000,
                "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
            })));
        }
        let rpc_id = 100000 + index as i64;
        lines.push(mc_started("thread-mc", &turn, "call_1", &args));
        lines.push(w_out(mc_request_with_id(
            rpc_id,
            "thread-mc",
            &turn,
            "call_1",
            &args,
        )));
        lines.push(w_await(json!({
            "id": rpc_id,
            "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
        })));
        lines.push(mc_completed(
            "thread-mc",
            &turn,
            "call_1",
            &args,
            "{\"selected\":[\"alpha\"]}",
            "completed",
            true,
        ));
        lines.push(turn_end("thread-mc", &turn, "completed"));
    }
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    for index in 0..TURNS {
        let (command, outcome) = transmit_direct(&mut fake, &format!("ask {index}"), true).await;
        assert!(
            matches!(outcome, TransmitOutcome::Accepted(_)),
            "turn {index} delivery: {outcome:?}"
        );
        let request_id = loop {
            match fake.event().await {
                AdapterEvent::RequestOpened {
                    request_id, kind, ..
                } if kind == "question" => break request_id,
                AdapterEvent::RunFinished { .. } => panic!("turn {index} never opened a card"),
                _ => {}
            }
        };
        match tokio::time::timeout(
            WAIT,
            fake.adapter
                .deliver_decision(&request_id, &mc_question(&["Alpha"])),
        )
        .await
        .unwrap()
        {
            canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
                assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed");
            }
            other => panic!("turn {index} decision: {other:?}"),
        }
        let _ = fake.finish(command).await;
    }
    let log = fake.stdin_log();
    let old = replies_with_id(&log, &json!(900000));
    assert_eq!(old.len(), 1);
    assert_eq!(old[0]["result"]["success"], false);
    assert_eq!(
        log.matches("Multiple-choice questions are not available in this session.")
            .count(),
        1,
        "only the old replay was refused"
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_mixed_native_collision_success_has_nonwait_phase() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_out(json!({
        "id": 1,
        "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mc", "turnId": "turn-1", "itemId": "exec-1",
            "command": "ls", "cwd": "/tmp"},
    })));
    lines.push(w_out(json!({
        "id": 1,
        "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mc", "turnId": "turn-1", "itemId": "exec-other",
            "command": "rm", "cwd": "/tmp"},
    })));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let mut question = None;
    let mut saw_permission = false;
    let mut closed_permission = false;
    while question.is_none() || !closed_permission {
        match fake.event().await {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } => {
                if kind == "question" {
                    question = Some(request_id);
                } else if kind == "permission" {
                    saw_permission = true;
                }
            }
            AdapterEvent::RequestClosed { request_id, .. } if request_id.contains("exec-1") => {
                closed_permission = true;
            }
            AdapterEvent::RunFinished { .. } => panic!("cards never opened"),
            _ => {}
        }
    }
    assert!(saw_permission);
    let request_id = question.unwrap();
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(_) => {}
        other => panic!("dynamic decision: {other:?}"),
    }
    let phase = loop {
        let event = fake.event().await;
        if matches!(event, AdapterEvent::Phase { .. }) {
            break event;
        }
    };
    assert!(
        matches!(
            phase,
            AdapterEvent::Phase { ref phase, .. }
                if !matches!(phase, Phase::AwaitingAnswer | Phase::AwaitingPermission)
        ),
        "ambiguous closed native sibling must not leave a wait phase: {phase:?}"
    );
    let _ = fake.finish(id).await;
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_contradictory_start_before_answer_closes_card_and_keeps_native_wait()
{
    let args = mc_args();
    let other = json!({
        "question": "Other?",
        "options": [{"id": "alpha", "label": "Alpha"}, {"id": "beta", "label": "Beta"}],
    });
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(json!({
        "id": 1,
        "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mc", "turnId": "turn-1", "itemId": "exec-1",
            "command": "ls", "cwd": "/tmp"},
    })));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &other));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice question was closed."},
    })));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let events = fake.finish(id).await;
    let opened_question = events
        .iter()
        .position(
            |event| matches!(event, AdapterEvent::RequestOpened { kind, .. } if kind == "question"),
        )
        .expect("question opened");
    let closed = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AdapterEvent::RequestClosed { reason, .. } if reason == "dynamic_start_conflict"
            )
        })
        .expect("contradiction closed the card");
    let opened_native = events
        .iter()
        .position(|event| {
            matches!(event, AdapterEvent::RequestOpened { kind, .. } if kind == "permission")
        })
        .expect("native permission opened");
    assert!(
        opened_question < opened_native && opened_native < closed,
        "exact repeated start must be harmless before the contradiction: {events:?}"
    );
    let phase_after = events[closed + 1..]
        .iter()
        .find_map(|event| match event {
            AdapterEvent::Phase { phase, .. } => Some(phase),
            _ => None,
        })
        .expect("exit phase after close");
    assert!(
        matches!(phase_after, &Phase::AwaitingPermission),
        "open native permission must own the phase after dynamic close: {events:?}"
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1, "no second write: {replies:?}");
    assert_eq!(replies[0]["result"]["success"], false);
    assert!(replies[0]["result"].get("structuredContent").is_none());
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_contradictory_start_after_answer_is_undetermined() {
    let args = mc_args();
    let other = json!({
        "question": "Other?",
        "options": [{"id": "alpha", "label": "Alpha"}, {"id": "beta", "label": "Beta"}],
    });
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request_with_id(
        100004,
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
    )));
    lines.push(w_await(json!({
        "id": 100004,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &other));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } if kind == "question" => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    let opening_phase = fake.event().await;
    assert!(matches!(
        opening_phase,
        AdapterEvent::Phase {
            phase: Phase::AwaitingAnswer,
            ..
        }
    ));
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Undetermined => {}
        other => panic!("post-answer contradiction must be undetermined: {other:?}"),
    }
    let phase = fake.event().await;
    assert!(
        matches!(
            phase,
            AdapterEvent::Phase { ref phase, .. }
                if !matches!(phase, Phase::AwaitingAnswer | Phase::AwaitingPermission)
        ),
        "post-answer contradiction must publish a non-wait phase: {phase:?}"
    );
    let _ = fake.finish(id).await;
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(100004));
    assert_eq!(replies.len(), 1, "only the original answer was written");
    assert_eq!(
        replies[0]["result"]["structuredContent"]["selected"],
        json!(["alpha"])
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_reply_then_conflicting_main_start_withholds_and_releases() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-A", "status": "inProgress"}}}),
    ));
    lines.push(turn_started("thread-mc", "turn-B"));
    lines.extend(user_message("thread-mc", "turn-A"));
    lines.push(mc_started("thread-mc", "turn-A", "call_1", &args));
    lines.push(w_out(mc_request_with_id(
        100001,
        "thread-mc",
        "turn-A",
        "call_1",
        &args,
    )));
    lines.push(w_await(json!({
        "id": 100001,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-B", "completed"));
    lines.extend(turn_exchange(12, "thread-mc", "turn-C"));
    lines.push(turn_end("thread-mc", "turn-C", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "contradictory new main turn must withhold: {outcome:?}"
    );
    let mut events = Vec::new();
    loop {
        let event = fake.event().await;
        let done = matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if input_command_id == id
        );
        events.push(event);
        if done {
            break;
        }
    }
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { end, .. }
            if *end == canterlot_worker::adapter::RunEnd::Failed
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    // Доставить поздний вызов и конец чужого/противоречивого хода до следующего ввода.
    let _ = fake.event().await;
    let _ = fake.event().await;
    let next = fake.start_turn("next").await;
    fake.finish(next).await;
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(100001));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    assert!(!log.contains("Pick?"));
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_adopted_mismatch_with_only_b_completion_releases() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(turn_started("thread-mc", "turn-A"));
    lines.extend(user_message("thread-mc", "turn-A"));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-B", "status": "inProgress"}}}),
    ));
    lines.push(mc_started("thread-mc", "turn-A", "call_1", &args));
    lines.push(w_out(mc_request_with_id(
        100002,
        "thread-mc",
        "turn-A",
        "call_1",
        &args,
    )));
    lines.push(w_await(json!({
        "id": 100002,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-B", "completed"));
    lines.extend(turn_exchange(12, "thread-mc", "turn-C"));
    lines.push(turn_end("thread-mc", "turn-C", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "reply B after adopted A must withhold: {outcome:?}"
    );
    let mut events = Vec::new();
    loop {
        let event = fake.event().await;
        let done = matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if input_command_id == id
        );
        events.push(event);
        if done {
            break;
        }
    }
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { end, .. }
            if *end == canterlot_worker::adapter::RunEnd::Failed
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    let _ = fake.event().await;
    let _ = fake.event().await;
    let next = fake.start_turn("next").await;
    fake.finish(next).await;
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(100002));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_announced_only_turn_reuse_is_rejected() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.push(w_in(10, "thread/compact/start", json!({})));
    lines.push(w_out(json!({"id": 10, "result": {}})));
    lines.push(turn_started("thread-mc", "turn-cc"));
    lines.push(note(
        "item/started",
        json!({"threadId": "thread-mc", "turnId": "turn-cc",
            "item": {"id": "cc-1", "type": "contextCompaction"}}),
    ));
    lines.push(note(
        "item/completed",
        json!({"completedAtMs": 2, "threadId": "thread-mc", "turnId": "turn-cc",
            "item": {"id": "cc-1", "type": "contextCompaction"}}),
    ));
    lines.push(turn_end("thread-mc", "turn-cc", "completed"));
    lines.push(w_in(11, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 11, "result": {"turn": {"id": "turn-cc", "status": "inProgress"}}}),
    ));
    lines.extend(user_message("thread-mc", "turn-cc"));
    lines.push(mc_started("thread-mc", "turn-cc", "call_1", &args));
    lines.push(w_out(mc_request_with_id(
        100003,
        "thread-mc",
        "turn-cc",
        "call_1",
        &args,
    )));
    lines.push(w_await(json!({
        "id": 100003,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-cc", "completed"));
    lines.extend(turn_exchange(12, "thread-mc", "turn-C"));
    lines.push(turn_end("thread-mc", "turn-C", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let compact = tokio::time::timeout(WAIT, fake.adapter.compact(Uuid::now_v7()))
        .await
        .unwrap();
    assert!(matches!(
        compact,
        canterlot_worker::adapter::CompactOutcome::Accepted
    ));
    loop {
        let event = fake.event().await;
        if matches!(event, AdapterEvent::Compacted { ok: true }) {
            break;
        }
    }
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "announced-only turn id reuse must withhold: {outcome:?}"
    );
    let events = fake.finish(id).await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "turn_merged",
            ..
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { end, .. }
            if *end == canterlot_worker::adapter::RunEnd::Failed
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    let _ = fake.event().await;
    let _ = fake.event().await;
    let next = fake.start_turn("next").await;
    fake.finish(next).await;
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(100003));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["success"], false);
    fake.close().await;
}

#[tokio::test]
async fn fresh_contradictory_main_start_refuses_open_dynamic_rpc() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request_with_id(
        100050,
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
    )));
    lines.push(turn_started("thread-mc", "turn-C"));
    lines.push(w_await(json!({
        "id": 100050,
        "result": {"success": false, "errorMessage": "Multiple-choice question was closed."},
    })));
    lines.push(turn_end("thread-mc", "turn-C", "completed"));
    lines.extend(turn_exchange(12, "thread-mc", "turn-2"));
    lines.push(turn_end("thread-mc", "turn-2", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let _request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } if kind == "question" => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    let mut events = Vec::new();
    loop {
        let event = fake.event().await;
        let done = matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if input_command_id == id
        );
        events.push(event);
        if done {
            break;
        }
    }
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { end, .. }
            if *end == canterlot_worker::adapter::RunEnd::Failed
    )));
    // Барьер: следующий turn/start отпускается двойником только после того,
    // как он прочитал отказ по RPC 100050 и сбросил его в stdin.log. Заодно
    // проверяем, что после противоречия сессия принимает новый ввод.
    let next = fake.start_turn("next").await;
    let next_events = fake.finish(next).await;
    assert!(next_events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { end, .. }
            if *end == canterlot_worker::adapter::RunEnd::Completed
    )));
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(100050));
    assert_eq!(replies.len(), 1, "one safe refusal: {replies:?}");
    assert_eq!(
        replies[0]["result"],
        json!({
            "success": false,
            "errorMessage": "Multiple-choice question was closed.",
        })
    );
    assert!(replies[0]["result"].get("structuredContent").is_none());
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_requires_verified_version_and_root_scope() {
    for (version, scope) in [("codex-cli 0.177.3", true), ("codex-cli 0.177.4", false)] {
        let lines = mc_handshake("thread-mc");
        let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
        std::fs::write(fake.dir.path().join("version"), version).unwrap();
        fake.adapter
            .set_multiple_choice_scope(Uuid::now_v7(), scope);
        fake.start().await;
        let entries = stdin_entries(&fake.dir);
        let start = entries
            .iter()
            .find(|entry| entry["method"] == "thread/start")
            .expect("thread/start");
        assert!(
            start["params"].get("dynamicTools").is_none(),
            "{version} scope={scope}: tool must not register"
        );
        assert!(
            !fake
                .dir
                .path()
                .join("codex-home-multiple-choice/thread-mc.json")
                .exists()
        );
        fake.close().await;
    }
}

#[tokio::test]
async fn codex_multiple_choice_denies_and_never_registers_a_copied_thread() {
    let args = mc_args();
    let mut lines =
        fork_handshake_with("thread-fork", json!({"thread": {"cliVersion": "0.177.4"}}));
    lines.extend(turn_exchange(10, "thread-fork", "turn-1"));
    lines.push(mc_started("thread-fork", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-fork", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-fork", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.spec.native_conversation_id = None;
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: None,
        side_mcp: true,
    });
    fake.start().await;
    let entries = stdin_entries(&fake.dir);
    let fork = entries
        .iter()
        .find(|entry| entry["method"] == "thread/fork")
        .expect("thread/fork");
    assert!(fork["params"].get("dynamicTools").is_none());
    assert!(
        entries
            .iter()
            .all(|entry| entry["method"] != "thread/start")
    );
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    match outcome {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("delivery: {other:?}"),
    }
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(
        replies[0]["result"],
        json!({"success": false, "errorMessage": "Multiple-choice questions are not available in this session."})
    );
    assert!(!log.contains("Pick?"));
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_resume_requires_our_stored_registration() {
    let root = TempDir::new().unwrap();
    let exe = root.path().join("fake-codex");
    fake_exec::write_executable(&exe, REPLAY, 0o700);
    std::os::unix::fs::symlink(repo_fixtures(), root.path().join("fixtures")).unwrap();
    let owner = root.path().join("owner-home");
    std::fs::create_dir_all(&owner).unwrap();
    std::fs::write(owner.join("config.toml"), "model = \"x\"\n").unwrap();
    let codex = CodexConfig {
        executable: exe.clone(),
        home_dir: Some(root.path().join("codex-home")),
        owner_home: Some(owner.clone()),
        home_policy: TempDirPolicy::Allow,
        ..Default::default()
    };
    std::fs::write(root.path().join("version"), "codex-cli 0.177.4").unwrap();
    let exec_dir = root.path().join("exec");
    let conversation = Uuid::now_v7();
    let group = TreeContainment::new().unwrap();
    let spec = |native: Option<&str>| StartSpec {
        execution_id: Uuid::now_v7(),
        generation: 1,
        workdir: root.path().into(),
        native_conversation_id: native.map(str::to_owned),
        profile: "codex".into(),
        model: "gpt-6-luna".into(),
        effort: "low".into(),
        permission_mode: "ask".into(),
        instructions: canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        isolate_mcp: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        disable_claude_auto_memory: false,
        fork: None,
    };
    let adapter = |conversation: Uuid| {
        let mut adapter = canterlot_worker::adapter::codex::CodexAdapter::new(
            codex.clone(),
            exec_dir.clone(),
            WAIT,
        );
        adapter.set_multiple_choice_scope(conversation, true);
        adapter
    };
    // Сначала настоящий новый корень: регистрация сохраняется.
    write_lines(&root, "evidence.jsonl", &mc_handshake("thread-mc"));
    let rollout = create_mc_rollout(root.path(), "thread-mc");
    rewrite_mc_thread_path(root.path(), "evidence.jsonl", "thread-mc", &rollout);
    let mut first = adapter(conversation);
    let started = tokio::time::timeout(WAIT, first.start(&spec(None), &group))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.native_conversation_id, "thread-mc");
    tokio::time::timeout(WAIT, first.close(CloseMode::Graceful, &group))
        .await
        .unwrap()
        .unwrap();
    assert!(
        root.path()
            .join("codex-home-multiple-choice/thread-mc.json")
            .is_file()
    );
    // Подмена каталога рулонов по тому же пути до возобновления: запись
    // остаётся, но привязка к физическому хранилищу не совпадает.
    let sessions = owner.join("sessions");
    let old_sessions = root.path().join("owner-sessions-before-replacement");
    std::fs::rename(&sessions, &old_sessions).unwrap();
    std::fs::create_dir(&sessions).unwrap();
    std::fs::write(sessions.join("rollout-thread-mc.jsonl"), b"{}").unwrap();
    let refusal_args = mc_args();
    let mut replaced_lines = mc_resume_handshake("thread-mc", &rollout);
    replaced_lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    replaced_lines.push(mc_started("thread-mc", "turn-1", "call_1", &refusal_args));
    replaced_lines.push(w_out(mc_request(
        "thread-mc",
        "turn-1",
        "call_1",
        &refusal_args,
    )));
    replaced_lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    replaced_lines.push(turn_end("thread-mc", "turn-1", "completed"));
    write_lines(&root, "evidence.jsonl", &replaced_lines);
    let _ = std::fs::remove_file(root.path().join("stdin.log"));
    let mut replaced: Box<dyn Adapter> = Box::new(adapter(conversation));
    let started = tokio::time::timeout(WAIT, replaced.start(&spec(Some("thread-mc")), &group))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.native_conversation_id, "thread-mc");
    let retry = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "ask".into(),
        files: vec![],
        settings: None,
    };
    replaced.set_direct_owner_input(retry.command_id, true);
    match tokio::time::timeout(WAIT, replaced.transmit(&retry, &group))
        .await
        .unwrap()
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("replaced-store delivery: {other:?}"),
    }
    let mut saw_replaced_card = false;
    loop {
        match tokio::time::timeout(WAIT, replaced.next_event())
            .await
            .unwrap()
        {
            AdapterEvent::RequestOpened { .. } => saw_replaced_card = true,
            AdapterEvent::RunFinished { .. } => break,
            AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(
        !saw_replaced_card,
        "resume through a replaced store path must fail closed"
    );
    let replaced_log = std::fs::read_to_string(root.path().join("stdin.log")).unwrap_or_default();
    assert!(replaced_log.contains("Multiple-choice questions are not available in this session."));
    tokio::time::timeout(WAIT, replaced.close(CloseMode::Graceful, &group))
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_dir_all(&sessions).unwrap();
    std::fs::rename(&old_sessions, &sessions).unwrap();
    // Возобновление с той же записью открывает карточку и подтверждает ответ.
    let args = mc_args();
    let mut lines = mc_resume_handshake("thread-mc", &rollout);
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"alpha\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    write_lines(&root, "evidence.jsonl", &lines);
    let mut second: Box<dyn Adapter> = Box::new(adapter(conversation));
    let started = tokio::time::timeout(WAIT, second.start(&spec(Some("thread-mc")), &group))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.native_conversation_id, "thread-mc");
    let t = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "ask".into(),
        files: vec![],
        settings: None,
    };
    let command = t.command_id;
    second.set_direct_owner_input(command, true);
    match tokio::time::timeout(WAIT, second.transmit(&t, &group))
        .await
        .unwrap()
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("resume delivery: {other:?}"),
    }
    let request_id = loop {
        match tokio::time::timeout(WAIT, second.next_event())
            .await
            .unwrap()
        {
            AdapterEvent::RequestOpened {
                request_id, kind, ..
            } if kind == "question" => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("resumed dynamic question never opened"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        second.deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_dynamic_tool_completed")
        }
        other => panic!("resume decision: {other:?}"),
    }
    tokio::time::timeout(WAIT, second.close(CloseMode::Graceful, &group))
        .await
        .unwrap()
        .unwrap();
    // Без записи тот же тред возобновляется, но вызов получает фиксированный отказ.
    std::fs::remove_file(
        root.path()
            .join("codex-home-multiple-choice/thread-mc.json"),
    )
    .unwrap();
    let mut lines = mc_resume_handshake("thread-mc", &rollout);
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    write_lines(&root, "evidence.jsonl", &lines);
    let mut third: Box<dyn Adapter> = Box::new(adapter(conversation));
    tokio::time::timeout(WAIT, third.start(&spec(Some("thread-mc")), &group))
        .await
        .unwrap()
        .unwrap();
    let t = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "ask".into(),
        files: vec![],
        settings: None,
    };
    third.set_direct_owner_input(t.command_id, true);
    match tokio::time::timeout(WAIT, third.transmit(&t, &group))
        .await
        .unwrap()
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("unregistered resume delivery: {other:?}"),
    }
    let mut saw_open = false;
    loop {
        match tokio::time::timeout(WAIT, third.next_event())
            .await
            .unwrap()
        {
            AdapterEvent::RequestOpened { .. } => saw_open = true,
            AdapterEvent::RunFinished { .. } => break,
            AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(!saw_open, "resume without our record must not open a card");
    let log = std::fs::read_to_string(root.path().join("stdin.log")).unwrap_or_default();
    assert!(log.contains("Multiple-choice questions are not available in this session."));
    tokio::time::timeout(WAIT, third.close(CloseMode::Graceful, &group))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn codex_multiple_choice_preanswer_cancel_clears_wait_phase() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "cancelled",
        "failed",
        false,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let events = fake.finish(id).await;
    let opened = events
        .iter()
        .position(
            |event| matches!(event, AdapterEvent::RequestOpened { kind, .. } if kind == "question"),
        )
        .expect("dynamic question opened");
    let closed = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AdapterEvent::RequestClosed { reason, .. } if reason == "cli_cancelled"
            )
        })
        .expect("pre-answer cancel closed the card");
    let nonwait = events[closed + 1..].iter().position(|event| {
        matches!(
            event,
            AdapterEvent::Phase { phase, .. }
                if !matches!(phase, Phase::AwaitingAnswer | Phase::AwaitingPermission)
        )
    });
    assert!(opened < closed);
    assert!(
        nonwait.is_some(),
        "cancel must publish the remaining/non-wait phase before turn end: {events:?}"
    );
    let log = fake.stdin_log();
    assert!(
        replies_with_id(&log, &json!(0)).is_empty(),
        "cancel before the owner's answer needs no reply"
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_requires_direct_owner_input_for_the_turn() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": false, "errorMessage": "Multiple-choice questions are not available in this session."},
    })));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", false).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let events = fake.finish(id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(
        replies[0]["result"],
        json!({"success": false, "errorMessage": "Multiple-choice questions are not available in this session."})
    );
    assert!(!log.contains("Pick?"));
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_missing_completion_is_undetermined_without_retry() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (_id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    let opening_phase = fake.event().await;
    assert!(matches!(
        opening_phase,
        AdapterEvent::Phase {
            phase: Phase::AwaitingAnswer,
            ..
        }
    ));
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Undetermined => {}
        other => panic!("missing completion must be undetermined: {other:?}"),
    }
    let phase = fake.event().await;
    assert!(
        matches!(
            phase,
            AdapterEvent::Phase { ref phase, .. }
                if !matches!(phase, Phase::AwaitingAnswer | Phase::AwaitingPermission)
        ),
        "timeout must publish a non-wait phase before the next notification: {phase:?}"
    );
    let log = fake.stdin_log();
    assert_eq!(
        replies_with_id(&log, &json!(0)).len(),
        1,
        "no retry after a missing completion"
    );
    fake.close().await;
}

#[tokio::test]
async fn codex_multiple_choice_malformed_completion_is_undetermined_without_retry() {
    let args = mc_args();
    let mut lines = mc_handshake("thread-mc");
    lines.extend(turn_exchange(10, "thread-mc", "turn-1"));
    lines.push(mc_started("thread-mc", "turn-1", "call_1", &args));
    lines.push(w_out(mc_request("thread-mc", "turn-1", "call_1", &args)));
    lines.push(w_await(json!({
        "id": 0,
        "result": {"success": true, "structuredContent": {"selected": ["alpha"]}},
    })));
    lines.push(mc_completed(
        "thread-mc",
        "turn-1",
        "call_1",
        &args,
        "{\"selected\":[\"beta\"]}",
        "completed",
        true,
    ));
    lines.push(turn_end("thread-mc", "turn-1", "completed"));
    let mut fake = with_mc_rollout(Fake::with_home(lines), "thread-mc");
    mc_version(&fake.dir);
    fake.adapter.set_multiple_choice_scope(Uuid::now_v7(), true);
    fake.start().await;
    let (id, outcome) = transmit_direct(&mut fake, "ask", true).await;
    assert!(matches!(outcome, TransmitOutcome::Accepted(_)));
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("question never opened"),
            _ => {}
        }
    };
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .deliver_decision(&request_id, &mc_question(&["Alpha"])),
    )
    .await
    .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Undetermined => {}
        other => panic!("mismatched completion must be undetermined: {other:?}"),
    }
    let _ = fake.finish(id).await;
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(
        replies.len(),
        1,
        "no second answer after uncertainty: {replies:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn replay_interrupt_end_to_end() {
    use canterlot_worker::adapter::InterruptOutcome;
    let mut fake = Fake::new(evidence_slice("interrupt", 1, 102));
    fake.start().await;
    // Фаза A: прерывание бегущего sleep.
    let id_a = fake.start_turn("sleep please").await;
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Acknowledged => {}
        other => panic!("interrupt: {other:?}"),
    }
    let events_a = fake.finish(id_a).await;
    assert!(
        !events_a.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Error,
                ..
            }
        )),
        "interrupted turn has no error block"
    );
    // Фаза B: прерывание при висящем разрешении, позднее согласие не применяется.
    let id_b = fake.start_turn("touch please").await;
    let request_id = loop {
        let event = fake.event().await;
        match &event {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id.clone(),
            AdapterEvent::RunFinished { .. } => panic!("approval never opened"),
            _ => {}
        }
    };
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Acknowledged => {}
        other => panic!("interrupt: {other:?}"),
    }
    fake.finish(id_b).await;
    use canterlot_worker::adapter::DecisionOutcome;
    match tokio::time::timeout(WAIT, fake.adapter.deliver_decision(&request_id, &allow()))
        .await
        .unwrap()
    {
        DecisionOutcome::NotApplied(reason) => assert_eq!(reason, "request_not_pending"),
        other => panic!("late decision: {other:?}"),
    }
    // Фаза C: следующий ход работает.
    let (_, events_c) = fake.send("after").await;
    assert!(Fake::final_text(&events_c).contains("AFTER"));
    fake.close().await;
}

fn model_page(ids: &[&str], next: Option<&str>) -> Value {
    let data: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "id": id, "model": id, "displayName": id, "description": "d",
                "hidden": false, "isDefault": *id == ids[0] && next.is_some(),
                "defaultReasoningEffort": "low",
                "supportedReasoningEfforts": [
                    {"reasoningEffort": "low", "description": "l"},
                    {"reasoningEffort": "high", "description": "h"},
                ],
                "inputModalities": ["text", "image"],
            })
        })
        .collect();
    json!({"data": data, "nextCursor": next})
}

#[tokio::test]
async fn session_model_list_reads_data_and_follows_next_cursor() {
    let mut lines = handshake("thread-mini");
    let start = lines.len() - 2;
    let pages = vec![
        w_in(3, "model/list", json!({})),
        w_out(json!({"id": 3, "result": model_page(&["gpt-6-luna"], Some("page-2"))})),
        w_in(4, "model/list", json!({})),
        w_out(json!({"id": 4, "result": model_page(&["gpt-6-astra"], None)})),
    ];
    lines.splice(start..start, pages);
    let mut fake = Fake::new(lines);
    fake.start().await;
    let lists: Vec<Value> = fake
        .stdin_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["method"] == "model/list")
        .collect();
    assert_eq!(lists.len(), 2, "both pages read: {lists:?}");
    assert_eq!(lists[1]["params"]["cursor"], "page-2");
    let mut t = fake.tx("hi");
    for (model, effort, ok) in [
        ("gpt-6-luna", "high", true),
        ("gpt-6-astra", "low", true),
        ("gpt-6-astra", "ultra", false),
        ("no-such-model", "low", false),
    ] {
        t.settings = Some(adapter::SettingsChange {
            model: Some(model.into()),
            effort: Some(effort.into()),
            ..Default::default()
        });
        assert_eq!(
            fake.adapter.validate_transmission(&t).is_ok(),
            ok,
            "{model}/{effort}"
        );
    }
    fake.close().await;
}

const PAGED_PROBE: &str = r#"#!/usr/bin/env python3
import json, sys, pathlib
d = pathlib.Path(__file__).parent
if '--version' in sys.argv:
    print('codex-cli 0.164.0'); sys.exit(0)
def model(i):
    return {"id": i, "model": i, "displayName": i, "description": "d", "hidden": False,
            "isDefault": i == "gpt-6.1-sol", "defaultReasoningEffort": "low",
            "supportedReasoningEfforts": [{"reasoningEffort": "low", "description": "l"}],
            "inputModalities": ["text"]}
for line in sys.stdin:
    msg = json.loads(line)
    (d / 'requests.log').open('a').write(line)
    m = msg.get('method'); i = msg.get('id'); p = msg.get('params') or {}
    if m == 'initialize':
        print(json.dumps({'id': i, 'result': {}}), flush=True)
    elif m == 'model/list':
        if p.get('cursor') == 'next-page':
            r = {'data': [model('gpt-6-luna')], 'nextCursor': None}
        else:
            r = {'data': [model('gpt-6.1-sol')], 'nextCursor': 'next-page'}
        print(json.dumps({'id': i, 'result': r}), flush=True)
"#;

#[tokio::test]
async fn discover_reads_every_model_list_page() {
    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("fake-codex");
    fake_exec::write_executable(&exe, PAGED_PROBE, 0o700);
    let catalog = tokio::time::timeout(
        WAIT,
        canterlot_worker::adapter::codex::discover(
            &CodexConfig {
                executable: exe,
                ..Default::default()
            },
            dir.path(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let ids: Vec<String> = catalog.models().into_iter().map(|m| m.id).collect();
    assert_eq!(ids, ["gpt-6.1-sol", "gpt-6-luna"]);
}

#[tokio::test]
async fn failed_history_lookup_never_sends_the_input_again() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "thread/turns/list", json!({})));
    lines.push(w_out(
        json!({"id": 10, "error": {"code": -32000, "message": "busy"}}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let mut t = fake.tx("retry");
    t.attempt = 2;
    let outcome = tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap();
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    assert!(!fake.stdin_methods().contains(&"turn/start".to_owned()));
    // Хода нет и не будет: исполнение не остаётся занятым.
    fake.finish(t.command_id).await;
    assert!(matches!(
        fake.event().await,
        AdapterEvent::Phase {
            phase: canterlot_worker::adapter::Phase::AwaitingInput,
            ..
        }
    ));
    fake.close().await;
}

#[tokio::test]
async fn retried_input_found_in_a_finished_turn_finishes_at_once_and_queue_moves_on() {
    // Форма хода после возобновления: убитый ход — `interrupted` (ev/resume.jsonl:107);
    // `inProgress` от убитого процесса этот процесс тоже не ведёт.
    for status in ["interrupted", "inProgress", "completed"] {
        let command = Uuid::now_v7();
        let mut lines = handshake("thread-mini");
        lines.push(w_in(10, "thread/turns/list", json!({})));
        lines.push(w_out(json!({"id": 10, "result": {"data": [{
            "id": "turn-old", "status": status, "error": null,
            "items": [{"id": "u-old", "type": "userMessage", "clientId": command.to_string(),
                "content": []}],
        }], "nextCursor": null}})));
        lines.extend(turn_exchange(11, "thread-mini", "turn-next"));
        lines.push(w_out(json!({
            "method": "turn/completed",
            "params": {"threadId": "thread-mini",
                "turn": {"id": "turn-next", "status": "completed", "items": []}},
        })));
        let mut fake = Fake::new(lines);
        fake.adapter.set_fork_at(true);
        fake.start().await;
        let retry = Transmission {
            command_id: command,
            attempt: 2,
            text: "again".into(),
            files: vec![],
            settings: None,
        };
        match tokio::time::timeout(WAIT, fake.adapter.transmit(&retry, &fake.group))
            .await
            .unwrap()
        {
            TransmitOutcome::Accepted(proof) => {
                assert_eq!(proof.kind, "codex_history_client_id", "{status}")
            }
            other => panic!("{status}: {other:?}"),
        }
        // Ход найден в истории и после процесса, который его вёл: он и есть точка разреза.
        assert_eq!(
            fake.adapter.fork_cut(command).as_deref(),
            Some("turn-old"),
            "{status}"
        );
        let finished = tokio::time::timeout(Duration::from_secs(3), fake.finish(command))
            .await
            .unwrap_or_else(|_| panic!("{status}: no RunFinished for the retried input"));
        // Историей доказано только `completed`: прерванный и оставшийся от убитого процесса
        // ход успехом не считается, иначе отчёт собрался бы из недописанного.
        let expected = match status {
            "completed" => canterlot_worker::adapter::RunEnd::Completed,
            "interrupted" => canterlot_worker::adapter::RunEnd::Interrupted,
            _ => canterlot_worker::adapter::RunEnd::Failed,
        };
        assert!(
            matches!(
                finished.last(),
                Some(AdapterEvent::RunFinished { usage, end, .. })
                    if usage.is_empty() && *end == expected
            ),
            "{status}: {finished:?}"
        );
        assert!(matches!(
            fake.event().await,
            AdapterEvent::Phase {
                phase: canterlot_worker::adapter::Phase::AwaitingInput,
                ..
            }
        ));
        assert!(
            !fake.stdin_methods().contains(&"turn/start".to_owned()),
            "{status}: input not sent again"
        );
        // Очередь идёт дальше: следующий ввод не упирается в turn_active.
        let (_, events) = fake.send("next").await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::RunFinished { .. })),
            "{status}"
        );
        fake.close().await;
    }
}

#[tokio::test]
async fn refused_terminal_cleanup_after_interrupt_is_reported() {
    use canterlot_worker::adapter::InterruptOutcome;
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(started(command_item("exec-1", "inProgress", None)));
    lines.push(w_in(11, "turn/interrupt", json!({})));
    lines.push(w_out(json!({"id": 11, "result": {}})));
    // Порядок записи: конец хода раньше списка терминалов (ev/interrupt_cleanup.jsonl:31-37).
    lines.push(note(
        "turn/completed",
        json!({"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "interrupted", "items": []}}),
    ));
    lines.push(w_in(12, "thread/backgroundTerminals/list", json!({})));
    lines.push(w_out(
        json!({"id": 12, "result": {"data": [{"itemId": "exec-1", "processId": "p-1"}]}}),
    ));
    lines.push(w_in(13, "thread/backgroundTerminals/terminate", json!({})));
    lines.push(w_out(
        json!({"id": 13, "error": {"code": -32000, "message": "terminate refused"}}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let id = fake.start_turn("run").await;
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Acknowledged => {}
        other => panic!("interrupt: {other:?}"),
    }
    let mut events = fake.finish(id).await;
    // Конец хода уже в очереди к моменту отказа: диагностика идёт за ним.
    events.push(fake.event().await);
    events.push(fake.event().await);
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::Diagnostic { kind, .. } if *kind == "interrupt_cleanup_failed"
        )),
        "{events:?}"
    );
    assert!(
        fake.stdin_methods()
            .contains(&"thread/backgroundTerminals/terminate".to_owned())
    );
    fake.close().await;
}

#[tokio::test]
async fn interrupt_terminates_the_running_command_in_the_captured_order() {
    use canterlot_worker::adapter::InterruptOutcome;
    // Конец хода приходит раньше ответа списка, а `sleep 45` ещё жив.
    let mut fake = Fake::new(evidence_slice("interrupt_cleanup", 1, 37));
    fake.start().await;
    let id = fake.start_turn("run").await;
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Acknowledged => {}
        other => panic!("interrupt: {other:?}"),
    }
    fake.finish(id).await;
    let terminate = fake
        .stdin_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["method"] == "thread/backgroundTerminals/terminate")
        .expect("the interrupted command is terminated");
    assert_eq!(terminate["params"]["processId"], "39207");
    fake.close().await;
}

fn user_message(thread: &str, turn: &str) -> Vec<String> {
    let item = json!({"id": "u-late", "type": "userMessage", "clientId": "late", "content": []});
    vec![
        note(
            "item/started",
            json!({"threadId": thread, "turnId": turn, "item": item}),
        ),
        note(
            "item/completed",
            json!({"threadId": thread, "turnId": turn, "completedAtMs": 1, "item": item}),
        ),
    ]
}

fn turn_response(request_id: i64, turn: &str) -> Vec<String> {
    vec![
        w_in(request_id, "turn/start", json!({})),
        w_out(json!({"id": request_id, "result": {"turn": {"id": turn, "status": "inProgress"}}})),
    ]
}

fn turn_end(thread: &str, turn: &str, status: &str) -> String {
    note(
        "turn/completed",
        json!({"threadId": thread, "turn": {"id": turn, "status": status, "items": []}}),
    )
}

async fn transmit(fake: &mut Fake, text: &str, limit: Duration) -> (Uuid, TransmitOutcome) {
    let t = fake.tx(text);
    let id = t.command_id;
    let outcome = tokio::time::timeout(limit, fake.adapter.transmit(&t, &fake.group))
        .await
        .expect("transmit stays within its limit");
    (id, outcome)
}

fn turn_started(thread: &str, turn: &str) -> String {
    note(
        "turn/started",
        json!({"threadId": thread, "turn": {"id": turn, "status": "inProgress", "items": []}}),
    )
}

#[tokio::test]
async fn turn_started_before_the_response_keeps_the_session_running() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let id = fake.start_turn("reversed").await;
    let events = fake.finish(id).await;
    assert!(
        !events.iter().any(
            |event| matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "turn_merged")
        ),
        "{events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn user_message_before_the_response_proves_delivery() {
    // На следующих ходах userMessage идёт через 10-20 мс после ответа, и его
    // пишет другая задача сервера: обратный порядок не должен терять доказательство.
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::with_deadline(lines, Duration::from_secs(2));
    fake.start().await;
    let id = fake.start_turn("reversed").await;
    fake.finish(id).await;
    fake.close().await;
}

#[tokio::test]
async fn steer_into_active_turn_is_proven_by_client_id_echo() {
    // Вливание в идущий ход: `turn/steer` с тем же `turnId`, доказательство —
    // `userMessage` с нашим `clientId`. Нового `turn/start` нет.
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(w_in(11, "turn/steer", json!({})));
    lines.push(w_out(json!({"id": 11, "result": {"turnId": "turn-1"}})));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::with_deadline(lines, Duration::from_secs(2));
    fake.start().await;
    let id = fake.start_turn("first").await;
    let steered = fake.tx("send now");
    let steer_id = steered.command_id;
    let outcome = tokio::time::timeout(WAIT, fake.adapter.steer(&steered))
        .await
        .expect("steer stays within its limit");
    assert!(
        matches!(
            outcome,
            SteerOutcome::Accepted(ref proof)
                if proof.command_id == steer_id && proof.kind == "codex_user_message_item"
        ),
        "steer proof: {outcome:?}"
    );
    let log = fake.stdin_log();
    assert_eq!(
        log.matches(r#""method":"turn/start""#).count(),
        1,
        "no second turn is opened"
    );
    let steer_line = log
        .lines()
        .find(|line| line.contains(r#""method":"turn/steer""#))
        .expect("turn/steer is sent");
    let steer_request: Value = serde_json::from_str(steer_line).unwrap();
    assert_eq!(
        steer_request["params"]["expectedTurnId"], "turn-1",
        "steer targets the running turn"
    );
    assert_eq!(
        steer_request["params"]["clientUserMessageId"],
        steer_id.to_string(),
        "proof key is the steered input"
    );
    let events = fake.finish(id).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == id
        )),
        "the running turn ends as usual: {events:?}"
    );
    fake.close().await;
}

/// Сервер подтвердил `turn/steer` тем же ходом, а элемент `userMessage`
/// приходит позже: это передача, а не неподтверждённый приём.
#[tokio::test]
async fn slow_steer_proof_is_transmitting_until_the_message_arrives() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(w_in(11, "turn/steer", json!({})));
    lines.push(w_out(json!({"id": 11, "result": {"turnId": "turn-1"}})));
    lines.push(w("sleep", json!(800)));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::with_deadline(lines, Duration::from_millis(300));
    fake.start().await;
    let first = fake.start_turn("first").await;
    let steered = fake.tx("send now");
    let steer_id = steered.command_id;
    let outcome = tokio::time::timeout(WAIT, fake.adapter.steer(&steered))
        .await
        .expect("steer stays within its limit");
    assert!(
        matches!(outcome, SteerOutcome::Transmitting),
        "slow proof is a transmission: {outcome:?}"
    );
    let mut accepted = false;
    for _ in 0..40 {
        if let AdapterEvent::InputAccepted { command_id } = fake.event().await
            && command_id == steer_id
        {
            accepted = true;
            break;
        }
    }
    assert!(accepted, "the late userMessage proves the steer");
    fake.finish(first).await;
}

#[tokio::test]
async fn steer_with_stale_turn_id_stays_queued() {
    // Гонка конца хода: сервер отверг `expectedTurnId` (`-32600`) — ввод
    // остаётся в очереди, следующим ходом уйдёт сам.
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(w_in(11, "turn/steer", json!({})));
    lines.push(w_out(
        json!({"id": 11, "error": {"code": -32600, "message": "expected active turn id `turn_wrong` but found `turn-1`"}}),
    ));
    let mut fake = Fake::with_deadline(lines, Duration::from_secs(2));
    fake.start().await;
    let _id = fake.start_turn("first").await;
    let steered = fake.tx("too late");
    let outcome = tokio::time::timeout(WAIT, fake.adapter.steer(&steered))
        .await
        .expect("steer stays within its limit");
    assert!(
        matches!(&outcome, SteerOutcome::NotApplicable(reason) if reason == "stale_turn"),
        "stale turn is not a refusal: {outcome:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn steer_without_turn_sends_nothing() {
    let mut fake = Fake::new(handshake("thread-mini"));
    fake.start().await;
    let steered = fake.tx("nowhere");
    let outcome = tokio::time::timeout(WAIT, fake.adapter.steer(&steered))
        .await
        .expect("steer stays within its limit");
    assert!(
        matches!(&outcome, SteerOutcome::NotApplicable(reason) if reason == "no_turn"),
        "{outcome:?}"
    );
    assert!(
        !fake.stdin_log().contains("turn/steer"),
        "no request without a running turn"
    );
    fake.close().await;
}

#[tokio::test]
async fn adopted_turn_ending_without_a_response_frees_the_next_input() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    lines.extend(turn_response(11, "turn-2"));
    lines.extend(user_message("thread-mini", "turn-2"));
    lines.push(turn_end("thread-mini", "turn-2", "completed"));
    let mut fake = Fake::with_deadline(lines, Duration::from_millis(300));
    fake.start().await;
    let id = fake.start_turn("first").await;
    fake.finish(id).await;
    let id = fake.start_turn("second").await;
    fake.finish(id).await;
    fake.close().await;
}

#[tokio::test]
async fn late_turn_start_response_adopts_the_turn() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w("sleep", json!(600)));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::with_deadline(lines, Duration::from_millis(150));
    fake.start().await;
    let (id, outcome) = transmit(&mut fake, "slow", WAIT).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    let events = fake.finish(id).await;
    assert!(
        events.iter().any(
            |event| matches!(event, AdapterEvent::InputAccepted { command_id } if *command_id == id)
        ),
        "{events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn turn_started_after_the_deadline_adopts_the_turn_before_the_response() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w("sleep", json!(600)));
    lines.push(turn_started("thread-mini", "turn-1"));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::with_deadline(lines, Duration::from_millis(150));
    fake.start().await;
    let (id, outcome) = transmit(&mut fake, "slow", WAIT).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    let events = fake.finish(id).await;
    assert!(
        events.iter().any(
            |event| matches!(event, AdapterEvent::InputAccepted { command_id } if *command_id == id)
        ),
        "{events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn late_turn_start_refusal_frees_the_queue() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w("sleep", json!(600)));
    lines.push(w_out(
        json!({"id": 10, "error": {"code": -32000, "message": "refused"}}),
    ));
    let mut fake = Fake::with_deadline(lines, Duration::from_millis(150));
    fake.start().await;
    let (id, outcome) = transmit(&mut fake, "slow", WAIT).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    fake.finish(id).await;
    assert!(matches!(
        fake.event().await,
        AdapterEvent::Phase {
            phase: canterlot_worker::adapter::Phase::AwaitingInput,
            ..
        }
    ));
    fake.close().await;
}

#[tokio::test]
async fn stale_and_malformed_main_turn_started_do_not_abort_live_turn() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-A"));
    lines.push(turn_end("thread-mini", "turn-A", "completed"));
    lines.push(w_in(11, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 11, "result": {"turn": {"id": "turn-B", "status": "inProgress"}}}),
    ));
    lines.extend(user_message("thread-mini", "turn-B"));
    lines.push(w_out(json!({
        "id": 1,
        "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mini", "turnId": "turn-B", "itemId": "exec-live",
            "command": "ls", "cwd": "/tmp"},
    })));
    lines.push(turn_started("thread-mini", "turn-A"));
    lines.push(note(
        "turn/started",
        json!({"threadId": "thread-mini", "turn": {"status": "inProgress", "items": []}}),
    ));
    lines.push(w_await(json!({"id": 1, "result": {"decision": "accept"}})));
    lines.push(note(
        "serverRequest/resolved",
        json!({"threadId": "thread-mini", "requestId": 1}),
    ));
    lines.push(turn_end("thread-mini", "turn-B", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let first = fake.start_turn("first").await;
    let first_events = fake.finish(first).await;
    assert!(first_events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == first
    )));
    let second = fake.start_turn("second").await;
    let mut events = Vec::new();
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            event @ AdapterEvent::RunFinished { .. } => {
                panic!("live turn ended before its request opened: {event:?}")
            }
            event => events.push(event),
        }
    };
    assert_eq!(request_id, "exec-live/1");
    match tokio::time::timeout(WAIT, fake.adapter.deliver_decision(&request_id, &allow()))
        .await
        .unwrap()
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(proof) => {
            assert_eq!(proof.proof_kind, "codex_server_request_resolved");
        }
        other => panic!("live B decision must still prove: {other:?}"),
    }
    events.extend(fake.finish(second).await);
    let finishes = events
        .iter()
        .filter(|event| {
            matches!(event, AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == second)
        })
        .count();
    assert_eq!(
        finishes, 1,
        "original B must terminate exactly once: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::Phase {
                phase: Phase::Generating,
                ..
            }
        )),
        "stale/malformed main start must not clobber the live wait phase: {events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn server_turn_end_returns_the_phase_to_awaiting_input() {
    // Ход без ввода canterlot (продолжение после субагента): приписывается последней
    // команде, становится приписанным запуском и тоже заканчивается фазой ожидания.
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    lines.push(turn_started("thread-mini", "turn-server"));
    lines.push(turn_end("thread-mini", "turn-server", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let id = fake.start_turn("run").await;
    fake.finish(id).await;
    let mut adopted = false;
    let mut finished = false;
    for _ in 0..8 {
        let event = fake.event().await;
        if matches!(event, AdapterEvent::RunAdopted { input_command_id } if input_command_id == id)
        {
            adopted = true;
        }
        finished = matches!(event, AdapterEvent::RunFinished { input_command_id, .. }
            if input_command_id == id);
        if adopted && finished {
            break;
        }
    }
    assert!(finished, "the server turn ends as a run");
    assert!(adopted, "the server-initiated turn must be adopted");
    let last = loop {
        let event = fake.event().await;
        if matches!(event, AdapterEvent::Phase { .. }) {
            break event;
        }
    };
    assert!(
        matches!(
            last,
            AdapterEvent::Phase {
                phase: canterlot_worker::adapter::Phase::AwaitingInput,
                ..
            }
        ),
        "{last:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn late_user_message_confirms_an_unconfirmed_input() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_response(10, "turn-1"));
    lines.push(w("sleep", json!(600)));
    lines.extend(user_message("thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::with_deadline(lines, Duration::from_millis(150));
    fake.start().await;
    let (id, outcome) = transmit(&mut fake, "late", WAIT).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    let events = fake.finish(id).await;
    assert!(
        events.iter().any(
            |event| matches!(event, AdapterEvent::InputAccepted { command_id } if *command_id == id)
        ),
        "{events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn turn_ending_without_a_user_message_leaves_the_proof_wait_at_once() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_response(10, "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "failed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (id, outcome) = transmit(&mut fake, "blocked", Duration::from_secs(5)).await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    fake.finish(id).await;
    fake.close().await;
}

fn awaits_owner(events: &[AdapterEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            AdapterEvent::RequestOpened { .. }
                | AdapterEvent::Phase {
                    phase: canterlot_worker::adapter::Phase::AwaitingPermission
                        | canterlot_worker::adapter::Phase::AwaitingAnswer,
                    ..
                }
        )
    })
}

fn waiting_status(thread: &str) -> String {
    note(
        "thread/status/changed",
        json!({"threadId": thread, "status": {"type": "active", "activeFlags": ["waitingOnApproval"]}}),
    )
}

fn child_approval(id: i64) -> String {
    w_out(
        json!({"id": id, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-child", "turnId": "turn-child", "itemId": "exec-child",
            "command": "cargo test", "cwd": "/tmp"}}),
    )
}

#[tokio::test]
async fn request_outside_a_turn_is_refused_without_a_card_or_a_phase() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    lines.push(waiting_status("thread-mini"));
    lines.push(w_out(
        json!({"id": 30, "method": "mcpServer/elicitation/request",
        "params": {"serverName": "s", "threadId": "thread-mini", "turnId": null, "mode": "url",
            "message": "Open.", "url": "https://example.invalid/a", "elicitationId": "e-1"}}),
    ));
    lines.push(child_approval(31));
    lines.push(w_out(
        json!({"id": 32, "method": "item/tool/requestUserInput",
        "params": {"threadId": "thread-child", "turnId": "turn-child", "itemId": "ask-child",
            "questions": [{"id": "q", "question": "Which?", "header": "h"}]}}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (_, mut events) = fake.send("run").await;
    let (url, more) = fake.reply_to(30).await;
    events.extend(more);
    let (command, more) = fake.reply_to(31).await;
    events.extend(more);
    let (question, more) = fake.reply_to(32).await;
    events.extend(more);
    assert_eq!(
        url["result"],
        json!({"action": "decline", "content": null, "_meta": null})
    );
    assert_eq!(command["result"], json!({"decision": "decline"}));
    assert_eq!(question["result"], json!({"answers": {}}));
    assert!(!awaits_owner(&events), "{events:?}");
    fake.close().await;
}

#[tokio::test]
async fn open_subagent_request_is_refused_when_the_main_turn_ends() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(child_approval(30));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (_, events) = fake.send("run").await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. })),
        "{events:?}"
    );
    let (reply, _) = fake.reply_to(30).await;
    assert_eq!(reply["result"], json!({"decision": "decline"}));
    fake.close().await;
}

#[tokio::test]
async fn interrupt_refuses_open_subagent_requests() {
    use canterlot_worker::adapter::InterruptOutcome;
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(child_approval(30));
    lines.push(w_in(11, "turn/interrupt", json!({})));
    lines.push(w_out(json!({"id": 11, "result": {}})));
    lines.push(turn_end("thread-mini", "turn-1", "interrupted"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    fake.start_turn("run").await;
    loop {
        if matches!(fake.event().await, AdapterEvent::RequestOpened { .. }) {
            break;
        }
    }
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Acknowledged => {}
        other => panic!("interrupt: {other:?}"),
    }
    let (reply, _) = fake.reply_to(30).await;
    assert_eq!(reply["result"], json!({"decision": "decline"}));
    fake.close().await;
}

/// `turn/interrupt` остался без ответа: исход неопределённый, супервизор закрывает
/// карточки и решений больше не принимает. Открытые запросы — и главного хода, и
/// субагента — получают отказ, иначе живой ход ждал бы ответа, которого дать некому.
#[tokio::test]
async fn undetermined_interrupt_refuses_every_open_request() {
    use canterlot_worker::adapter::InterruptOutcome;
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(
        json!({"id": 30, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "exec-main",
            "command": "cargo test", "cwd": "/tmp"}}),
    ));
    lines.push(child_approval(31));
    lines.push(w_in(11, "turn/interrupt", json!({})));
    let mut fake = Fake::new(lines);
    fake.start().await;
    fake.start_turn("run").await;
    let mut opened = 0;
    while opened < 2 {
        if matches!(fake.event().await, AdapterEvent::RequestOpened { .. }) {
            opened += 1;
        }
    }
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Undetermined => {}
        other => panic!("interrupt: {other:?}"),
    }
    let (main, _) = fake.reply_to(30).await;
    assert_eq!(main["result"], json!({"decision": "decline"}));
    let (child, _) = fake.reply_to(31).await;
    assert_eq!(child["result"], json!({"decision": "decline"}));
    fake.close().await;
}

// Строки-ответы из stdin-журнала по типизированному id: 0 и "0" — разные адресаты.
// Негативный контроль ниже: фильтр обязан видеть чужой ответ на запрещённом id,
// иначе пустые выдачи коллизионных тестов ничего не доказывают.
fn replies_with_id(log: &str, id: &Value) -> Vec<Value> {
    log.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|value| value.get("method").is_none() && value.get("id") == Some(id))
        .collect()
}

#[test]
fn reply_filter_catches_a_wrong_reply_on_the_prohibited_id() {
    let drained = "{\"id\":0,\"result\":{\"decision\":\"accept\"}}\n\
        {\"id\":7,\"result\":{\"decision\":\"accept\"}}\n";
    assert_eq!(replies_with_id(drained, &json!(0)).len(), 1);
    assert!(replies_with_id(drained, &json!("0")).is_empty());
    let wrong = format!(
        "{drained}{{\"id\":\"0\",\"error\":{{\"code\":-32601,\"message\":\"x\"}}}}\n\
         {{\"id\":0,\"result\":{{\"decision\":\"accept\"}}}}\n"
    );
    assert_eq!(
        replies_with_id(&wrong, &json!("0")).len(),
        1,
        "a wrong reply on the blocked string id must be caught"
    );
    assert_eq!(replies_with_id(&wrong, &json!(0)).len(), 2);
}

/// Неподдержанный запрос с тем же RPC id, что ждёт разрешение, наблюдён
/// до ответа владельца: на занятый id не уходит ни ошибка, ни решение,
/// карточка закрывается по коллизии. Барьерное разрешение на id 7 скрипт
/// наблюдает до `resolved`, а журнал читается только после graceful EOF.
#[tokio::test]
async fn unsupported_request_on_pending_rpc_id_does_not_answer_the_permission() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(
        json!({"id": 0, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "exec-main",
            "command": "cargo test", "cwd": "/tmp"}}),
    ));
    lines.push(w_out(json!({"id": 0, "method": "item/tool/call",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "dyn-1",
            "tool": "fancy", "marker": "MARKER-ARG"}})));
    // Барьер на другом id: скрипт отпускает ход, лишь прочитав этот ответ,
    // поэтому всё записанное адаптером раньше уже лежит в журнале.
    lines.push(w_out(
        json!({"id": 7, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "exec-barrier",
            "command": "cargo test --release", "cwd": "/tmp"}}),
    ));
    lines.push(w_await(json!({"id": 7, "result": {"decision": "accept"}})));
    lines.push(note(
        "serverRequest/resolved",
        json!({"threadId": "thread-mini", "requestId": 7}),
    ));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let id = fake.start_turn("run it").await;
    // Порядок карточек проверяем по фазам: сначала точная первая карточка,
    // затем ровно одно её закрытие по коллизии, и только потом барьерная.
    let opened = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RequestClosed { .. } => {
                panic!("the permission card closed before it opened")
            }
            AdapterEvent::RunFinished { .. } => panic!("the permission card never opened"),
            _ => {}
        }
    };
    assert_eq!(
        opened, "exec-main/0",
        "the first opened card is the numeric permission on id 0: {opened}"
    );
    let mut collisions = 0usize;
    let barrier_id = loop {
        match fake.event().await {
            AdapterEvent::RequestClosed {
                request_id: closed_id,
                reason,
            } if closed_id == opened => {
                assert_eq!(
                    reason, "rpc_id_collision",
                    "the main card closes only on the collision: {closed_id}"
                );
                collisions += 1;
                assert_eq!(
                    collisions, 1,
                    "exactly one collision close for the main card"
                );
            }
            AdapterEvent::RequestOpened {
                request_id,
                payload,
                ..
            } => {
                assert_eq!(
                    collisions, 1,
                    "the collision close precedes the barrier card"
                );
                assert_eq!(
                    request_id, "exec-barrier/7",
                    "the second opened card is the id 7 barrier, not a blocked approval: {request_id}"
                );
                assert_eq!(payload["tool_use_id"], json!("exec-barrier"), "{payload}");
                assert_eq!(
                    payload["command"],
                    json!("cargo test --release"),
                    "{payload}"
                );
                break request_id;
            }
            AdapterEvent::RequestClosed { .. } => {
                panic!("an unexpected card closed before the barrier opened")
            }
            AdapterEvent::RunFinished { .. } => panic!("barrier card never opened"),
            _ => {}
        }
    };
    fake.decide(&barrier_id, &allow()).await;
    fake.finish(id).await;
    fake.close().await;
    let log = fake.stdin_log();
    let barrier_replies = replies_with_id(&log, &json!(7));
    assert_eq!(
        barrier_replies.len(),
        1,
        "the barrier reply was observed before the log was read: {barrier_replies:?}"
    );
    assert_eq!(
        barrier_replies[0]["result"],
        json!({"decision": "accept"}),
        "{barrier_replies:?}"
    );
    let replies = replies_with_id(&log, &json!(0));
    assert!(
        replies.is_empty(),
        "no reply on the ambiguous id 0: {replies:?}"
    );
    assert!(
        !log.contains("MARKER-ARG"),
        "raw args never reach the wire log as a reply: {log}"
    );
}

/// Тот же конфликт, но решение владельца уже записано до того, как кадр
/// коллизии разобран: запись не отзываем, однако поздний resolved исход
/// не доказывает — результат честно неопределённый.
#[tokio::test]
async fn collision_after_the_decision_is_written_is_undetermined_not_applied() {
    use canterlot_worker::adapter::DecisionOutcome;
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(
        json!({"id": 0, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "exec-main",
            "command": "cargo test", "cwd": "/tmp"}}),
    ));
    // Скрипт отпускает коллизию и resolved только после того, как сам
    // прочитал и записал в журнал точный ответ владельца: порядок «запись
    // раньше коллизии» задан протоколом, а не планировщиком.
    lines.push(w_await(json!({"id": 0, "result": {"decision": "accept"}})));
    lines.push(w_out(json!({"id": 0, "method": "item/tool/call",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "dyn-1",
            "tool": "fancy"}})));
    lines.push(note(
        "serverRequest/resolved",
        json!({"threadId": "thread-mini", "requestId": 0}),
    ));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let id = fake.start_turn("run it").await;
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("the owner saw no card"),
            _ => {}
        }
    };
    match tokio::time::timeout(WAIT, fake.adapter.deliver_decision(&request_id, &allow()))
        .await
        .unwrap()
    {
        DecisionOutcome::Undetermined => {}
        other => panic!("ambiguous resolved must not prove the decision: {other:?}"),
    }
    fake.finish(id).await;
    fake.close().await;
    let log = fake.stdin_log();
    let replies = replies_with_id(&log, &json!(0));
    assert_eq!(
        replies.len(),
        1,
        "the written decision stands alone: {replies:?}"
    );
    assert_eq!(
        replies[0]["result"],
        json!({"decision": "accept"}),
        "written before the collision was observed: {replies:?}"
    );
}

/// Числовое разрешение открыто; разрешение со строковым id и тем же ключом
/// отклонено по рендер-ключу и бронирует строковый id само по себе:
/// неподдержанный запрос на нём ответа не получает, а числовое разрешение
/// владелец по-прежнему может принять.
#[tokio::test]
async fn render_blocked_string_id_gets_no_reply_and_the_first_stays_answerable() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(
        json!({"id": 0, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "exec-main",
            "command": "cargo test", "cwd": "/tmp"}}),
    ));
    lines.push(w_out(
        json!({"id": "0", "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "exec-main",
            "command": "cargo test --release", "cwd": "/tmp"}}),
    ));
    lines.push(w_out(json!({"id": "0", "method": "item/tool/call",
        "params": {"threadId": "thread-mini", "turnId": "turn-1", "itemId": "dyn-1",
            "tool": "fancy"}})));
    // Resolved отпускается только после того, как скрипт прочитал и записал
    // в журнал точный числовой ответ: журнал к проверке уже полон.
    lines.push(w_await(json!({"id": 0, "result": {"decision": "accept"}})));
    lines.push(note(
        "serverRequest/resolved",
        json!({"threadId": "thread-mini", "requestId": 0}),
    ));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let id = fake.start_turn("run it").await;
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("the owner saw no card"),
            _ => {}
        }
    };
    fake.decide(&request_id, &allow()).await;
    fake.finish(id).await;
    fake.close().await;
    let log = fake.stdin_log();
    let numeric = replies_with_id(&log, &json!(0));
    let stringy = replies_with_id(&log, &json!("0"));
    assert_eq!(
        numeric.len(),
        1,
        "the numeric permission is answered: {numeric:?}"
    );
    assert_eq!(
        numeric[0]["result"],
        json!({"decision": "accept"}),
        "{numeric:?}"
    );
    assert!(
        stringy.is_empty(),
        "no reply on the render-blocked string id: {stringy:?}"
    );
}

#[tokio::test]
async fn mcp_tool_approval_waits_for_the_owner_in_ask_mode() {
    let request = serde_json::from_str::<Value>(
        std::fs::read_to_string(repo_fixtures().join("elicitation.jsonl"))
            .unwrap()
            .lines()
            .nth(5)
            .unwrap(),
    )
    .unwrap()["data"]
        .clone();
    let mut request = request;
    request["params"]["threadId"] = json!("thread-mini");
    request["params"]["turnId"] = json!("turn-1");
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(request));
    lines.push(note(
        "serverRequest/resolved",
        json!({"threadId": "thread-mini", "requestId": 12}),
    ));
    lines.push(turn_end("thread-mini", "turn-1", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let id = fake.start_turn("save the preset").await;
    let (request_id, payload) = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened {
                request_id,
                kind,
                payload,
            } if kind == "permission" => break (request_id, payload),
            AdapterEvent::RunFinished { .. } => panic!("the owner saw no card"),
            _ => {}
        }
    };
    assert_eq!(payload["server"], "canterlot");
    assert!(matches!(
        fake.event().await,
        AdapterEvent::Phase {
            phase: canterlot_worker::adapter::Phase::AwaitingPermission,
            ..
        }
    ));
    fake.decide(&request_id, &allow()).await;
    // Сначала конец хода: ожидание ответа разбирает события и забрало бы его.
    fake.finish(id).await;
    let (reply, _) = fake.reply_to(12).await;
    assert_eq!(
        reply["result"],
        json!({"action": "accept", "content": {}, "_meta": null})
    );
    fake.close().await;
}

#[tokio::test]
async fn subagent_file_change_approval_carries_the_diff() {
    let change = json!({"id": "patch-child", "type": "fileChange", "status": "inProgress",
        "changes": [{"path": "/tmp/a.txt", "kind": {"type": "add"}, "diff": "hi\n"}]});
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(note(
        "item/started",
        json!({"threadId": "thread-child", "turnId": "turn-child", "item": change}),
    ));
    lines.push(w_out(
        json!({"id": 0, "method": "item/fileChange/requestApproval",
        "params": {"threadId": "thread-child", "turnId": "turn-child",
            "itemId": "patch-child", "reason": null, "grantRoot": null}}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    fake.start_turn("spawn").await;
    let payload = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { payload, .. } => break payload,
            AdapterEvent::RunFinished { .. } => panic!("request never opened"),
            _ => {}
        }
    };
    assert_eq!(payload["agent"], "subagent");
    assert_eq!(payload["changes"][0]["diff"], "hi\n", "{payload}");
}

#[tokio::test]
async fn refused_request_is_declined_without_the_owner() {
    let change = json!({"id": "patch-child", "type": "fileChange", "status": "inProgress",
        "changes": [{"path": "/tmp/a.txt", "kind": {"type": "add"}, "diff": "hi\n"}]});
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(note(
        "item/started",
        json!({"threadId": "thread-child", "turnId": "turn-child", "item": change}),
    ));
    lines.push(w_out(
        json!({"id": 0, "method": "item/fileChange/requestApproval",
        "params": {"threadId": "thread-child", "turnId": "turn-child",
            "itemId": "patch-child", "reason": null, "grantRoot": null}}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    fake.start_turn("spawn").await;
    let request_id = loop {
        match fake.event().await {
            AdapterEvent::RequestOpened { request_id, .. } => break request_id,
            AdapterEvent::RunFinished { .. } => panic!("request never opened"),
            _ => {}
        }
    };
    fake.adapter.refuse_request(&request_id, "too large").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fake.stdin_log().contains(r#""decision":"decline""#) {
            let _ =
                tokio::time::timeout(Duration::from_millis(50), fake.adapter.next_event()).await;
        }
    })
    .await
    .expect("the server must get an explicit decline");
}

#[tokio::test]
async fn effort_only_change_is_checked_against_the_current_model() {
    let mut fake = Fake::new(handshake("thread-mini"));
    fake.start().await;
    let mut t = fake.tx("hi");
    // Модель сессии gpt-6-luna: у неё нет ultra, у модели по умолчанию есть.
    for (effort, ok) in [("ultra", false), ("max", true)] {
        t.settings = Some(adapter::SettingsChange {
            effort: Some(effort.into()),
            ..Default::default()
        });
        assert_eq!(
            fake.adapter.validate_transmission(&t).is_ok(),
            ok,
            "{effort}"
        );
    }
    fake.close().await;
}

#[tokio::test]
async fn rejected_turn_keeps_the_previous_settings() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "error": {"code": -32600, "message": "effort not allowed"}}),
    ));
    lines.extend(turn_exchange(11, "thread-mini", "turn-1"));
    lines.push(note(
        "turn/completed",
        json!({"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "completed", "items": []}}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let mut t = fake.tx("hi");
    t.settings = Some(adapter::SettingsChange {
        effort: Some("high".into()),
        permission_mode: Some("bypass".into()),
        ..Default::default()
    });
    let out = tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap();
    assert!(matches!(out, TransmitOutcome::Rejected(_)), "{out:?}");
    fake.send("plain").await;
    let starts: Vec<Value> = fake
        .stdin_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["method"] == "turn/start")
        .map(|message| message["params"].clone())
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(
        starts[1]["effort"], "low",
        "rejected effort not kept: {}",
        starts[1]
    );
    fake.close().await;
}

#[tokio::test]
async fn merged_turn_response_does_not_commit_requested_settings() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-A"));
    lines.push(turn_end("thread-mini", "turn-A", "completed"));
    lines.push(w_in(11, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 11, "result": {"turn": {"id": "turn-A", "status": "inProgress"}}}),
    ));
    lines.extend(turn_exchange(12, "thread-mini", "turn-C"));
    lines.push(turn_end("thread-mini", "turn-C", "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let first = fake.start_turn("first").await;
    fake.finish(first).await;
    let mut t = fake.tx("merged");
    t.settings = Some(adapter::SettingsChange {
        effort: Some("high".into()),
        permission_mode: Some("bypass".into()),
        ..Default::default()
    });
    let out = tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap();
    assert!(matches!(out, TransmitOutcome::Undetermined), "{out:?}");
    let next = fake.start_turn("plain").await;
    fake.finish(next).await;
    let starts: Vec<Value> = fake
        .stdin_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["method"] == "turn/start")
        .map(|message| message["params"].clone())
        .collect();
    assert_eq!(starts.len(), 3, "{starts:?}");
    assert_eq!(
        starts[2].get("effort"),
        Some(&json!("low")),
        "contradictory response must not commit requested effort: {}",
        starts[2]
    );
    fake.close().await;
}

async fn next_mcp_snapshot(fake: &mut Fake) -> Vec<(String, String)> {
    match fake.event().await {
        AdapterEvent::McpServers { servers } => servers
            .into_iter()
            .map(|server| (server.name, server.status))
            .collect(),
        other => panic!("expected an MCP snapshot, got {other:?}"),
    }
}

async fn next_mcp_snapshot_skipping_others(fake: &mut Fake) -> Vec<(String, String)> {
    loop {
        if let AdapterEvent::McpServers { servers } = fake.event().await {
            return servers
                .into_iter()
                .map(|server| (server.name, server.status))
                .collect();
        }
    }
}

/// Уведомления до `thread/start` копятся и становятся первым снимком; отказ
/// сервера canterlot по-прежнему даёт необязательную диагностику.
#[tokio::test]
async fn codex_mcp_status_before_thread_start_becomes_the_first_snapshot() {
    let mut lines = vec![
        w_in(0, "initialize", json!({"clientInfo": {"name": "t"}})),
        w_out(json!({"id": 0, "result": {"codexHome": "/h"}})),
        w_in_notification("initialized"),
        note(
            "mcpServer/startupStatus/updated",
            json!({"name": "canterlot", "status": "starting", "threadId": "thread-main"}),
        ),
        note(
            "mcpServer/startupStatus/updated",
            json!({"name": "canterlot", "status": "failed", "threadId": "thread-main",
                "failureReason": "CANARY-PRE-THREAD"}),
        ),
        w_in(1, "account/read", json!({"refreshToken": false})),
        w_out(
            json!({"id": 1, "result": {"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true}}),
        ),
        w_in(2, "config/read", json!({})),
        w_out(json!({"id": 2, "result": "<omitted: test>"})),
        note(
            "mcpServer/startupStatus/updated",
            json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
        ),
        note(
            "mcpServer/startupStatus/updated",
            json!({"name": "docs", "status": "starting", "threadId": "thread-main"}),
        ),
        w_in(3, "thread/start", json!({})),
        w_out(json!({"id": 3, "result": thread_result("thread-main", "gpt-6-luna")})),
    ];
    lines.push(w_out(json!("@exit")));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let diagnostic = fake.event().await;
    assert!(
        matches!(
            diagnostic,
            AdapterEvent::Diagnostic {
                kind: "mcp_unavailable",
                required: false,
                ..
            }
        ),
        "{diagnostic:?}"
    );
    let snapshot = next_mcp_snapshot(&mut fake).await;
    assert_eq!(
        snapshot,
        vec![
            ("canterlot".to_owned(), "connected".to_owned()),
            ("docs".to_owned(), "starting".to_owned())
        ]
    );
    assert!(!format!("{snapshot:?}").contains("CANARY-PRE-THREAD"));
    fake.close().await;
}

/// Изменения после старта приходят снимками: прежние имена не теряются, дубликаты
/// не задваивают строки, чужой тред и причина отказа в снимок не попадают.
#[tokio::test]
async fn codex_mcp_status_updates_keep_names_and_drop_foreign_or_raw_fields() {
    let canary = "CANARY-STATUS-FIELDS";
    let mut lines = handshake("thread-main");
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "docs", "status": "starting", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "foreign", "status": "ready", "threadId": "thread-other",
            "failureReason": canary}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "docs", "status": "failed", "threadId": "thread-main",
            "failureReason": canary, "error": {"message": canary}}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "unknown", "status": "some-new-word", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "canterlot ", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "https://canary.example/mcp", "status": "ready",
            "threadId": "thread-main"}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    assert!(next_mcp_snapshot(&mut fake).await.is_empty());
    assert_eq!(
        next_mcp_snapshot(&mut fake).await,
        vec![("canterlot".to_owned(), "connected".to_owned())]
    );
    assert_eq!(
        next_mcp_snapshot(&mut fake).await,
        vec![
            ("canterlot".to_owned(), "connected".to_owned()),
            ("docs".to_owned(), "starting".to_owned())
        ]
    );
    assert_eq!(
        next_mcp_snapshot(&mut fake).await,
        vec![
            ("canterlot".to_owned(), "connected".to_owned()),
            ("docs".to_owned(), "failed".to_owned())
        ]
    );
    let with_unknown = next_mcp_snapshot(&mut fake).await;
    assert_eq!(
        with_unknown,
        vec![
            ("canterlot".to_owned(), "connected".to_owned()),
            ("docs".to_owned(), "failed".to_owned()),
            ("unknown".to_owned(), "unknown".to_owned())
        ],
        "a repeated notification does not republish, an unknown word is not success, \
         and a malformed name adds nothing"
    );
    assert!(!format!("{with_unknown:?}").contains(canary));
    fake.close().await;
}

/// Изолированная сессия показывает только canterlot и серверы, оставленные ей
/// владельцем; статусы чужих серверов не расширяют список.
#[tokio::test]
async fn codex_mcp_status_in_an_isolated_session_stays_within_the_allowlist() {
    let mut lines = handshake("thread-main");
    lines[5] = w_out(json!({"id": 2, "result": {"config": {
        "mcp_servers": {"canterlot": {"enabled": true}},
        "features": {"apps": false, "plugins": false},
    }}}));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "codex_apps", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "context7", "status": "ready", "threadId": "thread-main"}),
    ));
    let mut fake = Fake::with_home(lines);
    fake.spec.isolate_mcp = true;
    fake.start().await;
    assert!(next_mcp_snapshot(&mut fake).await.is_empty());
    assert_eq!(
        next_mcp_snapshot(&mut fake).await,
        vec![("canterlot".to_owned(), "connected".to_owned())]
    );
    fake.close().await;
}

/// Конец процесса убирает прежние строки: пустой снимок идёт до `ProcessExited`.
#[tokio::test]
async fn codex_mcp_status_is_cleared_when_the_process_exits() {
    let mut lines = handshake("thread-main");
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.push(w_out(json!("@exit")));
    let mut fake = Fake::new(lines);
    fake.start().await;
    assert!(next_mcp_snapshot(&mut fake).await.is_empty());
    assert_eq!(
        next_mcp_snapshot(&mut fake).await,
        vec![("canterlot".to_owned(), "connected".to_owned())]
    );
    assert!(
        next_mcp_snapshot(&mut fake).await.is_empty(),
        "the old process rows are removed"
    );
    assert!(matches!(
        fake.event().await,
        AdapterEvent::ProcessExited { .. }
    ));
}

/// Перезапуск процесса заменяет прежний снимок: сначала пусто, затем только
/// наблюдения нового процесса; старые имена в новый снимок не переезжают.
#[tokio::test]
async fn codex_mcp_status_is_replaced_after_an_instructions_restart() {
    let mut lines = handshake("thread-main");
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
    ));
    // Второй процесс повторяет рукопожатие из того же файла и возобновляет тред.
    lines.push(w_in(10, "thread/resume", json!({})));
    lines.push(w_out(json!({
        "id": 10,
        "result": thread_result("thread-main", "gpt-6-luna"),
    })));
    lines.push(note(
        "mcpServer/startupStatus/updated",
        json!({"name": "docs", "status": "ready", "threadId": "thread-main"}),
    ));
    lines.extend(turn_exchange(11, "thread-main", "turn-second"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    assert!(next_mcp_snapshot(&mut fake).await.is_empty());
    assert_eq!(
        next_mcp_snapshot(&mut fake).await,
        vec![("canterlot".to_owned(), "connected".to_owned())]
    );

    let mut change = fake.tx("second");
    change.settings = Some(adapter::SettingsChange {
        instructions: Some(canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: "changed instructions".into(),
            preset_id: None,
            revision: 1,
            title: String::new(),
        }),
        ..Default::default()
    });
    match tokio::time::timeout(WAIT, fake.adapter.transmit(&change, &fake.group))
        .await
        .expect("transmit must finish")
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("delivery after restart: {other:?}"),
    }
    let mut cleared = false;
    let snapshot = loop {
        let snapshot = next_mcp_snapshot_skipping_others(&mut fake).await;
        if snapshot.is_empty() {
            cleared = true;
            continue;
        }
        break snapshot;
    };
    assert!(
        cleared,
        "the retired process rows are cleared before the new snapshot"
    );
    assert_eq!(
        snapshot,
        vec![("docs".to_owned(), "connected".to_owned())],
        "the new process reports only its own server"
    );
    fake.close().await;
}

/// CLI без уведомлений о статусе не получает новых запросов, а снимок остаётся
/// пустым: отсутствие отчёта не выдаётся за список серверов.
#[tokio::test]
async fn codex_without_mcp_status_notifications_asks_for_nothing_extra() {
    let mut fake = Fake::new(handshake("thread-main"));
    fake.start().await;
    assert!(next_mcp_snapshot(&mut fake).await.is_empty());
    assert!(
        fake.stdin_methods()
            .iter()
            .all(|method| !method.contains("mcpServerStatus")),
        "{:?}",
        fake.stdin_methods()
    );
    fake.close().await;
}

#[tokio::test]
async fn restart_resumes_thread_by_id() {
    let mut fake = Fake::new(evidence_slice("resume", 38, 73));
    fake.spec.native_conversation_id = Some("01a171c3-4681-7b81-bd8b-be81cac722c8".into());
    let native = fake.start().await;
    assert_eq!(native, "01a171c3-4681-7b81-bd8b-be81cac722c8");
    let methods = fake.stdin_methods();
    assert!(methods.contains(&"thread/resume".to_owned()));
    assert!(!methods.contains(&"thread/start".to_owned()));
    fake.close().await;
}

#[cfg(feature = "synthetic-adapter")]
#[test]
fn catalog_strings_are_owned_and_synthetic_catalog_unchanged() {
    let catalog = model_list_catalog();
    let entries = adapter::catalog_with(None, None, Some(&catalog), None, None);
    let codex = entries
        .iter()
        .find(|entry| entry.harness == "codex")
        .unwrap();
    let first: &String = &codex.models[0].id;
    assert_eq!(first, "gpt-6.1-sol");
    let entries = adapter::catalog();
    let synthetic = entries
        .iter()
        .find(|entry| entry.harness == "synthetic-codex")
        .unwrap();
    assert_eq!(synthetic.provider, "codex");
    assert!(
        synthetic
            .models
            .iter()
            .any(|model| model.id == "synthetic-large")
    );
}

fn error_text(events: &[AdapterEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::Error,
                ..
            } => Some("error-block"),
            AdapterEvent::BlockFinal { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[tokio::test]
async fn start_refused_when_cli_missing_or_old_or_broken() {
    use canterlot_worker::adapter::AdapterError;
    let dir = TempDir::new().unwrap();
    for (executable, expected) in [
        (PathBuf::from("/nonexistent-codex-binary"), "cli_not_found"),
        (dir.path().join("old"), "cli_too_old"),
        (dir.path().join("broken"), "cli_version_failed"),
        (dir.path().join("hung"), "cli_version_timeout"),
    ] {
        if expected == "cli_too_old" {
            fake_exec::write_executable(&executable, "#!/bin/sh\necho 'codex-cli 0.1.0'\n", 0o700);
        }
        if expected == "cli_version_failed" {
            fake_exec::write_executable(&executable, "#!/bin/sh\nexit 1\n", 0o700);
        }
        if expected == "cli_version_timeout" {
            fake_exec::write_executable(&executable, "#!/bin/sh\nexec sleep 300\n", 0o700);
        }
        let context = AdapterContext {
            transmit_deadline: WAIT,
            ready_deadline: WAIT,
            exec_dir: dir.path().join("exec"),
            claude_code: None,
            codex: Some(CodexConfig {
                executable,
                ..Default::default()
            }),
            opencode: None,
            pi: None,
            delegate_mcp_servers: Vec::new(),
        };
        let mut adapter = adapter::registry_with("codex", &context).expect("Codex registered");
        adapter.set_cli_version_probe(Duration::from_millis(100));
        let mut spec = StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 1,
            workdir: dir.path().into(),
            native_conversation_id: None,
            profile: "codex".into(),
            model: "gpt-6-luna".into(),
            effort: "low".into(),
            permission_mode: "ask".into(),
            instructions: canterlot_worker::adapter::InstructionSpec {
                mode: canterlot_worker::adapter::InstructionMode::Owner,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        };
        spec.workdir = dir.path().into();
        let group = TreeContainment::new().unwrap();
        match tokio::time::timeout(WAIT, adapter.start(&spec, &group))
            .await
            .unwrap()
        {
            Err(AdapterError::StartFailed(reason)) => assert_eq!(reason, expected),
            other => panic!("expected {expected}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn start_fails_when_app_server_exits_at_once() {
    use canterlot_worker::adapter::AdapterError;
    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("quitter");
    fake_exec::write_executable(
        &exe,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.164.0'; exit 0; fi\nexit 1\n",
        0o700,
    );
    let context = AdapterContext {
        transmit_deadline: WAIT,
        ready_deadline: WAIT,
        exec_dir: dir.path().join("exec"),
        claude_code: None,
        codex: Some(CodexConfig {
            executable: exe,
            ..Default::default()
        }),
        opencode: None,
        pi: None,
        delegate_mcp_servers: Vec::new(),
    };
    let mut adapter = adapter::registry_with("codex", &context).expect("Codex registered");
    let spec = StartSpec {
        execution_id: Uuid::now_v7(),
        generation: 1,
        workdir: dir.path().into(),
        native_conversation_id: None,
        profile: "codex".into(),
        model: "gpt-6-luna".into(),
        effort: "low".into(),
        permission_mode: "ask".into(),
        instructions: canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        isolate_mcp: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        disable_claude_auto_memory: false,
        fork: None,
    };
    let group = TreeContainment::new().unwrap();
    match tokio::time::timeout(WAIT, adapter.start(&spec, &group))
        .await
        .unwrap()
    {
        Err(AdapterError::StartFailed(reason)) => assert_eq!(reason, "app_server_failed"),
        other => panic!("expected app_server_failed, got {other:?}"),
    }
}

// Codex 0.164 переносит состояние в sqlite при первом запуске на доме: app-server
// пишет об этом в stderr и не отвечает на initialize. Ждать дольше обычного шага
// обязательно, иначе перенос убивают на середине.
#[tokio::test]
async fn start_waits_out_state_db_backfill_reported_on_stderr() {
    let standard = handshake("thread-mini");
    let mut lines = vec![
        standard[0].clone(),
        w(
            "err",
            json!({"msg": "state db backfill is running at /h; waiting up to 30s before retrying startup initialization"}),
        ),
        w("sleep", json!(3_000)),
        standard[1].clone(),
    ];
    lines.extend(standard.into_iter().skip(2));
    let mut fake = Fake::with_timing(lines, Duration::from_secs(2), Duration::from_secs(20));
    assert_eq!(fake.start().await, "thread-mini");
    match fake.event().await {
        AdapterEvent::Diagnostic { kind, .. } => assert_eq!(kind, "codex_state_backfill"),
        other => panic!("expected backfill diagnostic, got {other:?}"),
    }
    fake.close().await;
}

#[tokio::test]
async fn start_reports_stuck_state_db_backfill() {
    use canterlot_worker::adapter::AdapterError;
    let standard = handshake("thread-mini");
    let lines = vec![
        standard[0].clone(),
        w(
            "err",
            json!({"msg": "state db backfill is running at /h; waiting up to 30s before retrying startup initialization"}),
        ),
        w(
            "err",
            json!({"msg": "Error: failed to initialize sqlite state runtime: timed out waiting for state db backfill for /h (status: running)"}),
        ),
        w("out", json!("@exit")),
    ];
    let mut fake = Fake::with_timing(lines, Duration::from_secs(2), Duration::from_secs(20));
    match tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .unwrap()
    {
        Err(AdapterError::StartFailed(reason)) => assert_eq!(reason, "codex_state_backfill_stuck"),
        other => panic!("expected codex_state_backfill_stuck, got {other:?}"),
    }
}

#[tokio::test]
async fn start_fails_at_normal_step_without_backfill() {
    use canterlot_worker::adapter::AdapterError;
    let standard = handshake("thread-mini");
    let mut fake = Fake::with_timing(
        vec![standard[0].clone()],
        Duration::from_secs(2),
        Duration::from_secs(20),
    );
    let started = std::time::Instant::now();
    match tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .unwrap()
    {
        Err(AdapterError::StartFailed(reason)) => assert_eq!(reason, "app_server_failed"),
        other => panic!("expected app_server_failed, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn start_refused_when_not_logged_in() {
    let mut lines = handshake("thread-mini");
    lines[4] = w_out(json!({"id": 1, "result": {"account": null, "requiresOpenaiAuth": true}}));
    let mut fake = Fake::new(lines);
    use canterlot_worker::adapter::AdapterError;
    match tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .unwrap()
    {
        Err(AdapterError::StartFailed(reason)) => assert_eq!(reason, "auth_required"),
        other => panic!("expected auth_required, got {other:?}"),
    }
}

#[tokio::test]
async fn start_refused_when_resume_fails() {
    let mut lines = handshake("thread-mini");
    lines.pop();
    lines.push(w_in(3, "thread/resume", json!({})));
    lines.push(w_out(
        json!({"id": 3, "error": {"code": -32600, "message": "no such thread"}}),
    ));
    let mut fake = Fake::new(lines);
    fake.spec.native_conversation_id = Some("thread-mini".into());
    use canterlot_worker::adapter::AdapterError;
    match tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .unwrap()
    {
        Err(AdapterError::StartFailed(reason)) => assert_eq!(reason, "resume_failed"),
        other => panic!("expected resume_failed, got {other:?}"),
    }
}

fn failed_turn(thread: &str, turn: &str, error: Value) -> Vec<String> {
    let mut lines = handshake(thread);
    lines.extend(turn_exchange(10, thread, turn));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": thread, "turn": {"id": turn, "status": "failed", "error": error, "items": []}},
    })));
    lines
}

async fn run_failed_turn(lines: Vec<String>, text: &str) -> Vec<AdapterEvent> {
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (_, events) = fake.send(text).await;
    fake.close().await;
    events
}

#[tokio::test]
async fn unauthorized_mid_turn_error_block() {
    let events = run_failed_turn(
        failed_turn(
            "thread-mini",
            "turn-1",
            json!({"codexErrorInfo": "unauthorized", "message": "login expired"}),
        ),
        "hi",
    )
    .await;
    assert!(error_text(&events).contains("codex login"), "{events:?}");
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "auth_required",
            required: false,
            ..
        }
    )));
}

#[tokio::test]
async fn unknown_model_maps_to_warning_error_and_finish() {
    let mut fake = Fake::new(evidence_slice("service_failure", 44, 71));
    fake.start().await;
    let (_, events) = fake.send("hi").await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Warning,
                ..
            }
        )),
        "model metadata warning block"
    );
    assert!(
        error_text(&events).contains("Модель не найдена"),
        "{events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn retrying_errors_never_end_the_turn() {
    let mut fake = Fake::new(evidence_slice("service_failure", 1, 43));
    fake.start().await;
    let id = fake.start_turn("reply ok").await;
    let mut retries = 0;
    loop {
        let event = fake.event().await;
        match &event {
            AdapterEvent::Phase {
                phase: adapter::Phase::Generating,
                summary: Some(summary),
                ..
            } if summary.contains("повтор") => retries += 1,
            AdapterEvent::RunFinished {
                input_command_id, ..
            } if *input_command_id == id => break,
            AdapterEvent::RunFinished { .. } => {}
            _ => {}
        }
        if retries >= 6 {
            break;
        }
    }
    assert_eq!(retries, 6);
    use canterlot_worker::adapter::InterruptOutcome;
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Acknowledged => {}
        other => panic!("interrupt: {other:?}"),
    }
    let events = fake.finish(id).await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Error,
                ..
            }
        )),
        "retries alone are not an error"
    );
    fake.close().await;
}

#[tokio::test]
async fn server_error_classes_have_russian_names() {
    let events = run_failed_turn(
        failed_turn(
            "thread-mini",
            "turn-1",
            json!({"codexErrorInfo": {"serverOverloaded": {"httpStatusCode": 503}}, "message": "busy"}),
        ),
        "hi",
    )
    .await;
    assert!(
        error_text(&events).contains("Сервер перегружен (HTTP 503)"),
        "{events:?}"
    );
}

#[tokio::test]
async fn gateway_budget_does_not_exhaust_the_subscription() {
    let events = run_failed_turn(
        failed_turn(
            "thread-mini",
            "turn-1",
            json!({"codexErrorInfo": "gatewaySpendLimitExceeded", "message": "gateway budget"}),
        ),
        "hi",
    )
    .await;
    assert!(error_text(&events).contains("Исчерпан бюджет шлюза Codex"));
    assert!(!events.iter().any(|e| matches!(e, AdapterEvent::Limit(_))));
}

#[tokio::test]
async fn usage_limit_exceeded_reports_reached_and_error() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(json!({
        "method": "account/rateLimits/updated",
        "params": {
            "threadId": "thread-mini",
            "rateLimits": {
                "limitId": "codex",
                "primary": {"windowDurationMins": 300, "usedPercent": 50.0, "resetsAt": 4102444800u64},
                "secondary": {"windowDurationMins": 10080, "usedPercent": 100.0, "resetsAt": 4102444800u64},
            },
        },
    })));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "failed",
            "error": {"codexErrorInfo": "usageLimitExceeded", "message": "capped"}, "items": []}},
    })));
    let events = run_failed_turn(lines, "hi").await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Limit(canterlot_worker::adapter::LimitFact::Reached { .. })
    )));
    assert!(
        error_text(&events).contains("Исчерпан лимит Codex"),
        "{events:?}"
    );
}

#[tokio::test]
async fn rate_limit_exceeded_reads_fresh_limits() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "failed",
            "error": {"codexErrorInfo": "rateLimitExceeded", "message": "slow down"}, "items": []}},
    })));
    let events = run_failed_turn(lines, "hi").await;
    // Свежий probe account/rateLimits/read дал окна: есть Observed и Reached.
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Limit(canterlot_worker::adapter::LimitFact::Reached { .. })
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Limit(canterlot_worker::adapter::LimitFact::Observed { .. })
    )));
}

// Ответ свежего чтения для зонда: тот же двойник проигрывает его по методу.
fn fresh_read_lines(result: Value) -> Vec<String> {
    vec![
        w_in(1, "account/rateLimits/read", json!({})),
        w_out(json!({"id": 1, "result": result})),
    ]
}

fn rate_limited_turn(read: Value) -> Vec<String> {
    let mut lines = failed_turn(
        "thread-mini",
        "turn-1",
        json!({"codexErrorInfo": "rateLimitExceeded", "message": "slow down"}),
    );
    lines.extend(fresh_read_lines(read));
    lines
}

fn quiet_read() -> Value {
    json!({"rateLimits": {"limitId": "codex",
        "primary": {"windowDurationMins": 300, "usedPercent": 40.0, "resetsAt": 1792927784},
        "secondary": {"windowDurationMins": 10080, "usedPercent": 10.0, "resetsAt": 1793514584}},
        "ordinaryUsageAllowed": true})
}

#[tokio::test]
async fn rate_limit_without_exhausted_window_is_an_error_block_without_reached() {
    let events = run_failed_turn(rate_limited_turn(quiet_read()), "hi").await;
    assert!(
        error_text(&events).contains("Codex ограничил частоту запросов"),
        "{events:?}"
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        AdapterEvent::Limit(canterlot_worker::adapter::LimitFact::Reached { .. })
    )));
}

#[tokio::test]
async fn usage_limit_with_a_failed_read_still_stops_the_queue() {
    let mut lines = failed_turn(
        "thread-mini",
        "turn-1",
        json!({"codexErrorInfo": "usageLimitExceeded", "message": "capped"}),
    );
    lines.push(w_in(1, "account/rateLimits/read", json!({})));
    lines.push(w_out(
        json!({"id": 1, "error": {"code": -32000, "message": "no route"}}),
    ));
    let events = run_failed_turn(lines, "hi").await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::Limit(canterlot_worker::adapter::LimitFact::Reached { .. })
        )),
        "{events:?}"
    );
    assert!(error_text(&events).contains("Исчерпан лимит Codex"));
}

#[tokio::test]
async fn limit_failure_turn_end_survives_dropped_event_polls() {
    let mut fake = Fake::new(rate_limited_turn(quiet_read()));
    fake.start().await;
    let id = fake.start_turn("hi").await;
    // Как супервизор: next_event опрашивается коротко и бросается.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut events = vec![];
    while std::time::Instant::now() < deadline {
        if let Ok(event) =
            tokio::time::timeout(Duration::from_millis(1), fake.adapter.next_event()).await
        {
            let done = matches!(event, AdapterEvent::RunFinished { input_command_id, .. } if input_command_id == id);
            events.push(event);
            if done {
                break;
            }
        }
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunFinished { .. })),
        "turn end lost: {events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::RunFinished { .. })
    ));
    let after = fake.event().await;
    assert!(
        matches!(
            after,
            AdapterEvent::Phase {
                phase: canterlot_worker::adapter::Phase::AwaitingInput,
                ..
            }
        ),
        "{after:?}"
    );
    assert!(error_text(&events).contains("Codex ограничил частоту запросов"));
    fake.close().await;
}

#[tokio::test]
async fn context_window_exceeded_is_context_exhausted() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "failed",
            "error": {"codexErrorInfo": "contextWindowExceeded", "message": "full"}, "items": []}},
    })));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (_, events) = fake.send("hi").await;
    // ContextExhausted идёт сразу за RunFinished: учёт уже записан.
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
    );
    let mut saw_exhausted = false;
    for _ in 0..3 {
        let event = fake.event().await;
        if matches!(event, AdapterEvent::ContextExhausted) {
            saw_exhausted = true;
            break;
        }
    }
    assert!(saw_exhausted);
    fake.close().await;
}

#[tokio::test]
async fn interrupted_turn_finishes_without_error() {
    let mut fake = Fake::new(evidence_slice("interrupt", 1, 36));
    fake.start().await;
    let id = fake.start_turn("sleep please").await;
    use canterlot_worker::adapter::InterruptOutcome;
    match tokio::time::timeout(WAIT, fake.adapter.interrupt())
        .await
        .unwrap()
    {
        InterruptOutcome::Acknowledged => {}
        other => panic!("interrupt: {other:?}"),
    }
    let events = fake.finish(id).await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Error,
                ..
            }
        )),
        "{events:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn system_error_is_optional() {
    let mut fake = Fake::new(evidence_slice("service_failure", 44, 71));
    fake.start().await;
    let _ = fake.start_turn("hi").await;
    let mut saw_system_error = false;
    for _ in 0..30 {
        let event = fake.event().await;
        if matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "codex_system_error",
                required: false,
                ..
            }
        ) {
            saw_system_error = true;
            break;
        }
        if matches!(event, AdapterEvent::RunFinished { .. }) {
            break;
        }
    }
    assert!(saw_system_error);
    fake.close().await;
}

#[tokio::test]
async fn thread_closed_is_required() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(json!({
        "method": "thread/closed",
        "params": {"threadId": "thread-mini"},
    })));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let _ = fake.start_turn("hi").await;
    let mut saw = false;
    for _ in 0..10 {
        let event = fake.event().await;
        if matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "thread_closed",
                required: true,
                ..
            }
        ) {
            saw = true;
            break;
        }
        if matches!(event, AdapterEvent::RunFinished { .. }) {
            break;
        }
    }
    assert!(saw, "required thread_closed diagnostic");
    fake.close().await;
}

#[tokio::test]
async fn merged_turn_response_is_required_and_undetermined() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": "thread-mini",
            "turn": {"id": "turn-1", "status": "completed", "error": null, "items": []}},
    })));
    lines.push(w_in(11, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 11, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let t = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "hi".into(),
        files: vec![],
        settings: None,
    };
    match tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap()
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("first delivery: {other:?}"),
    }
    fake.finish(t.command_id).await;
    // Второй ответ переиспользует знакомый turn.id: очередь останавливается.
    let t2 = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "again".into(),
        files: vec![],
        settings: None,
    };
    match tokio::time::timeout(WAIT, fake.adapter.transmit(&t2, &fake.group))
        .await
        .unwrap()
    {
        TransmitOutcome::Undetermined => {}
        other => panic!("expected undetermined merge, got {other:?}"),
    }
    let mut saw_merge = false;
    for _ in 0..10 {
        let event = fake.event().await;
        if matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "turn_merged",
                required: true,
                ..
            }
        ) {
            saw_merge = true;
            break;
        }
    }
    assert!(saw_merge, "required turn_merged diagnostic");
    fake.close().await;
}

#[tokio::test]
async fn process_exit_mid_turn_is_undetermined_then_exited() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(w("out", Value::String("@exit".into())));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let t = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "hi".into(),
        files: vec![],
        settings: None,
    };
    // Ответ на turn/start прочитан, дальше процесс умер: исход не определён.
    match tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap()
    {
        TransmitOutcome::Undetermined => {}
        other => panic!("expected undetermined, got {other:?}"),
    }
    loop {
        let event = fake.event().await;
        if matches!(event, AdapterEvent::ProcessExited { .. }) {
            break;
        }
    }
}

#[tokio::test]
async fn unsupported_request_gets_error_reply_and_diagnostic() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w_out(json!({
        "id": 20, "method": "attestation/generate", "params": {"threadId": "thread-mini"},
    })));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "completed", "error": null, "items": []}},
    })));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (_, events) = fake.send("hi").await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "unsupported_server_request",
            required: false,
            ..
        }
    )));
    // Ответ уходит в трубу раньше конца хода, но двойник читает его сам по себе.
    let (reply, _) = fake.reply_to(20).await;
    assert_eq!(reply["error"]["code"], -32601);
    fake.close().await;
}

#[tokio::test]
async fn malformed_line_is_optional_and_stream_continues() {
    let mut lines = handshake("thread-mini");
    lines.extend(turn_exchange(10, "thread-mini", "turn-1"));
    lines.push(w("out", json!({"__raw__": "not json"})));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": "thread-mini", "turn": {"id": "turn-1", "status": "completed", "error": null, "items": []}},
    })));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (_, events) = fake.send("hi").await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "unparsed_line",
            required: false,
            ..
        }
    )));
    fake.close().await;
}

#[tokio::test]
async fn hung_server_that_stops_reading_cannot_block_the_supervisor() {
    let mut lines = handshake("thread-mini");
    // Сервер перестаёт читать stdin, а ввод больше буфера трубы.
    lines.push(w("sleep", json!(30_000)));
    let mut fake = Fake::with_deadline(lines, Duration::from_millis(300));
    fake.start().await;
    let mut t = fake.tx("x");
    t.text = "x".repeat(200_000);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        fake.adapter.transmit(&t, &fake.group),
    )
    .await
    .expect("a hung pipe stops the supervisor loop");
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    loop {
        if matches!(fake.event().await, AdapterEvent::ProcessExited { .. }) {
            break;
        }
    }
    fake.close().await;
}

#[tokio::test]
async fn broken_pipe_is_undetermined() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
    ));
    lines.push(w("out", Value::String("@exit".into())));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let t = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "hi".into(),
        files: vec![],
        settings: None,
    };
    // Ответ прочитан, дальше процесс умер в ожидании доказательства.
    match tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap()
    {
        TransmitOutcome::Undetermined => {}
        other => panic!("expected undetermined, got {other:?}"),
    }
    loop {
        let event = fake.event().await;
        if matches!(event, AdapterEvent::ProcessExited { .. }) {
            break;
        }
    }
    // После выхода: тоже не определено, а не отказ.
    let t = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "hi".into(),
        files: vec![],
        settings: None,
    };
    match tokio::time::timeout(WAIT, fake.adapter.transmit(&t, &fake.group))
        .await
        .unwrap()
    {
        TransmitOutcome::Undetermined => {}
        other => panic!("expected undetermined, got {other:?}"),
    }
}

fn smoke_flag(value: Option<&str>) -> bool {
    value == Some("1")
}

fn live_smoke_enabled() -> bool {
    smoke_flag(std::env::var("CANTERLOT_CODEX_SMOKE").ok().as_deref())
}

/// Бинарник живых прогонов: `CANTERLOT_CODEX_BIN` (как у `delegated_mcp_live`), прежнее имя
/// `CANTERLOT_CODEX_EXECUTABLE`, иначе `codex` из PATH. Так новый CLI из изолированного
/// префикса проверяется до обновления глобальной установки.
fn smoke_executable() -> PathBuf {
    std::env::var_os("CANTERLOT_CODEX_BIN")
        .or_else(|| std::env::var_os("CANTERLOT_CODEX_EXECUTABLE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| "codex".into())
}

fn smoke_config() -> CodexConfig {
    CodexConfig {
        executable: smoke_executable(),
        ..Default::default()
    }
}

#[test]
fn live_smoke_is_skipped_without_the_flag() {
    assert!(!smoke_flag(None));
    assert!(!smoke_flag(Some("")));
    assert!(!smoke_flag(Some("true")));
    assert!(smoke_flag(Some("1")));
}

// Короткий живой зонд нового CLI (НЕ запускается в обычных тестах): короткий ход, смена
// усилия на следующем ходе, команда оболочки с вливанием ввода (`turn/steer`) посреди хода и
// прерывание. Три дешёвых хода; усилие проверяется по `turn_context` рулона треда.
#[tokio::test]
async fn live_probe() {
    if !live_smoke_enabled() {
        eprintln!("SKIP: set CANTERLOT_CODEX_SMOKE=1 to run live Codex turns");
        return;
    }
    let model = std::env::var("CANTERLOT_CODEX_SMOKE_MODEL").unwrap_or("gpt-6-luna".into());
    let dir = TempDir::new().unwrap();
    let workdir = dir.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&workdir)
            .status()
            .unwrap()
            .success()
    );
    let config = smoke_config();
    let catalog = canterlot_worker::adapter::codex::discover(&config, dir.path())
        .await
        .expect("discover against the real CLI");
    eprintln!("PROBE: cli={:?}", catalog.version);
    let entry = catalog
        .models
        .iter()
        .find(|entry| entry.id == model)
        .unwrap_or_else(|| panic!("{model} not in the catalog"));
    eprintln!("PROBE: model={model} efforts={:?}", entry.efforts);
    let context = AdapterContext {
        transmit_deadline: Duration::from_secs(60),
        ready_deadline: Duration::from_secs(60),
        exec_dir: dir.path().join("exec"),
        claude_code: None,
        codex: Some(config),
        opencode: None,
        pi: None,
        delegate_mcp_servers: Vec::new(),
    };
    let mut adapter = adapter::registry_with("codex", &context).expect("Codex registered");
    let group = TreeContainment::new().unwrap();
    let spec = StartSpec {
        execution_id: Uuid::now_v7(),
        generation: 1,
        workdir: workdir.clone(),
        native_conversation_id: None,
        profile: "codex".into(),
        model: model.clone(),
        effort: "low".into(),
        permission_mode: "bypass".into(),
        instructions: canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        isolate_mcp: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        disable_claude_auto_memory: false,
        fork: None,
    };
    let started = tokio::time::timeout(Duration::from_secs(90), adapter.start(&spec, &group))
        .await
        .expect("start in time")
        .expect("live start works");
    eprintln!("PROBE: start ok, thread={}", started.native_conversation_id);
    let text = |body: &str| Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: body.into(),
        files: vec![],
        settings: None,
    };
    async fn admit(adapter: &mut Box<dyn Adapter>, group: &TreeContainment, input: &Transmission) {
        match tokio::time::timeout(Duration::from_secs(120), adapter.transmit(input, group))
            .await
            .expect("transmit in time")
        {
            TransmitOutcome::Accepted(proof) => assert_eq!(proof.command_id, input.command_id),
            other => panic!("live delivery: {other:?}"),
        }
    }
    async fn until(
        adapter: &mut Box<dyn Adapter>,
        mut done: impl FnMut(&AdapterEvent) -> bool,
    ) -> Vec<AdapterEvent> {
        let mut events = vec![];
        loop {
            let event = tokio::time::timeout(Duration::from_secs(240), adapter.next_event())
                .await
                .expect("event in time");
            let stop = done(&event);
            events.push(event);
            if stop {
                return events;
            }
        }
    }
    // Команда оболочки началась (фаза `shell`) или ход уже кончился.
    fn shell_or_end(event: &AdapterEvent, id: Uuid) -> bool {
        matches!(event, AdapterEvent::Phase { tool_name: Some(name), .. } if name == "shell")
            || matches!(event, AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == id)
    }
    fn finished(id: Uuid) -> impl FnMut(&AdapterEvent) -> bool {
        move |event| {
            matches!(event, AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == id)
        }
    }

    // Короткий ход без инструментов.
    let first = text("Reply with exactly CANTERLOT-PROBE. Do not use tools.");
    admit(&mut adapter, &group, &first).await;
    let events = until(&mut adapter, finished(first.command_id)).await;
    assert!(Fake::final_text(&events).contains("CANTERLOT-PROBE"));
    eprintln!("PROBE: short turn ok");

    // Смена усилия и команда оболочки; посреди хода вливается второй ввод.
    let mut tool =
        text("Run the shell command `sleep 8 && echo PROBE-TOOL` and then reply with its output.");
    tool.settings = Some(canterlot_worker::adapter::SettingsChange {
        effort: Some("medium".into()),
        ..Default::default()
    });
    assert_eq!(adapter.validate_transmission(&tool), Ok(()));
    admit(&mut adapter, &group, &tool).await;
    let tool_id = tool.command_id;
    let mut events = until(&mut adapter, move |event| shell_or_end(event, tool_id)).await;
    eprintln!("PROBE: tool call visible: {:?}", events.last());
    assert!(
        matches!(events.last(), Some(AdapterEvent::Phase { .. })),
        "the turn ended before the shell started"
    );
    let steer = text("Also append the word STEERED at the very end of your final reply.");
    let outcome = tokio::time::timeout(Duration::from_secs(60), adapter.steer(&steer))
        .await
        .expect("steer in time");
    eprintln!("PROBE: steer outcome {outcome:?}");
    assert!(matches!(outcome, SteerOutcome::Accepted(_)), "{outcome:?}");
    events.extend(until(&mut adapter, finished(tool.command_id)).await);
    let reply = Fake::final_text(&events);
    eprintln!("PROBE: tool turn reply {reply:?}");
    assert!(reply.contains("PROBE-TOOL"), "{reply}");
    assert!(reply.contains("STEERED"), "{reply}");

    // Прерывание долгой команды.
    let sleeping = text("Run the shell command `sleep 30` and then reply DONE.");
    admit(&mut adapter, &group, &sleeping).await;
    let sleeping_id = sleeping.command_id;
    let events = until(&mut adapter, move |event| shell_or_end(event, sleeping_id)).await;
    assert!(
        matches!(events.last(), Some(AdapterEvent::Phase { .. })),
        "the turn ended before the shell started"
    );
    match tokio::time::timeout(Duration::from_secs(30), adapter.interrupt())
        .await
        .expect("interrupt in time")
    {
        canterlot_worker::adapter::InterruptOutcome::Acknowledged => {}
        other => panic!("live interrupt: {other:?}"),
    }
    let events = until(&mut adapter, finished(sleeping.command_id)).await;
    eprintln!(
        "PROBE: interrupt acknowledged, run finished: {:?}",
        events.last()
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        adapter.close(CloseMode::Graceful, &group),
    )
    .await
    .expect("close in time")
    .expect("live close works");

    // Усилие хода в рулоне треда: первый ход low, второй medium.
    let efforts = rollout_efforts(&started.native_conversation_id);
    eprintln!("PROBE: turn_context efforts {efforts:?}");
    assert_eq!(
        efforts.first().map(String::as_str),
        Some("low"),
        "{efforts:?}"
    );
    assert!(
        efforts.iter().any(|effort| effort == "medium"),
        "{efforts:?}"
    );
}

/// Значения `effort` из записей `turn_context` рулона треда в доме владельца: дом canterlot
/// ссылается на его `sessions`.
fn rollout_efforts(thread_id: &str) -> Vec<String> {
    let sessions = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".codex"))
        .join("sessions");
    fn find(dir: &std::path::Path, needle: &str) -> Option<PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = find(&path, needle) {
                    return Some(found);
                }
            } else if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains(needle))
            {
                return Some(path);
            }
        }
        None
    }
    let rollout = find(&sessions, thread_id).expect("thread rollout");
    std::fs::read_to_string(rollout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["type"] == "turn_context")
        .filter_map(|record| record["payload"]["effort"].as_str().map(str::to_owned))
        .collect()
}

const PIXEL_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 0, 1, 0, 0, 5, 0, 1, 13, 10,
    45, 180, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

// Живой прогон владельца (НЕ запускается в обычных тестах): настоящий codex,
// временный git-репозиторий, профиль owner. Печатает подтверждённые факты
// рядом с пунктами OPEN плана; цена — около восьми дешёвых ходов.
#[tokio::test]
async fn live_smoke() {
    if !live_smoke_enabled() {
        eprintln!("SKIP: set CANTERLOT_CODEX_SMOKE=1 to run live Codex turns");
        return;
    }
    let model = std::env::var("CANTERLOT_CODEX_SMOKE_MODEL").unwrap_or("gpt-6-luna".into());
    let dir = TempDir::new().unwrap();
    let workdir = dir.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workdir)
        .status()
        .unwrap();
    let config = smoke_config();
    let catalog = canterlot_worker::adapter::codex::discover(&config, dir.path())
        .await
        .expect("discover against the real CLI");
    eprintln!(
        "SMOKE: models={} (catalog OPEN closed)",
        catalog.models.len()
    );
    assert!(catalog.models.iter().any(|entry| entry.id == model));
    let context = AdapterContext {
        transmit_deadline: Duration::from_secs(60),
        ready_deadline: Duration::from_secs(60),
        exec_dir: dir.path().join("exec"),
        claude_code: None,
        codex: Some(config),
        opencode: None,
        pi: None,
        delegate_mcp_servers: Vec::new(),
    };
    let mut adapter = adapter::registry_with("codex", &context).expect("Codex registered");
    let group = TreeContainment::new().unwrap();
    let spec = StartSpec {
        execution_id: Uuid::now_v7(),
        generation: 1,
        workdir: workdir.clone(),
        native_conversation_id: None,
        profile: "codex".into(),
        model: model.clone(),
        effort: "low".into(),
        permission_mode: "ask".into(),
        instructions: canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        isolate_mcp: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        disable_claude_auto_memory: false,
        fork: None,
    };
    let started = tokio::time::timeout(Duration::from_secs(90), adapter.start(&spec, &group))
        .await
        .expect("start in time")
        .expect("live start works");
    eprintln!(
        "SMOKE: thread={} (start/resume OPEN checked below)",
        started.native_conversation_id
    );

    async fn send(
        adapter: &mut Box<dyn Adapter>,
        group: &TreeContainment,
        transmission: Transmission,
    ) -> (Uuid, Vec<AdapterEvent>) {
        let id = transmission.command_id;
        match tokio::time::timeout(
            Duration::from_secs(120),
            adapter.transmit(&transmission, group),
        )
        .await
        .expect("transmit in time")
        {
            TransmitOutcome::Accepted(proof) => assert_eq!(proof.command_id, id),
            other => panic!("live delivery: {other:?}"),
        }
        let mut events = vec![];
        loop {
            let event = tokio::time::timeout(Duration::from_secs(240), adapter.next_event())
                .await
                .expect("event in time");
            let done = matches!(
                event,
                AdapterEvent::RunFinished {
                    input_command_id,
                    ..
                } if input_command_id == id
            );
            events.push(event);
            if done {
                return (id, events);
            }
        }
    }
    fn text(transmission_text: &str) -> Transmission {
        Transmission {
            command_id: Uuid::now_v7(),
            attempt: 1,
            text: transmission_text.into(),
            files: vec![],
            settings: None,
        }
    }
    async fn open_request(adapter: &mut Box<dyn Adapter>, id: Uuid, kind: &str) -> (String, Value) {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(180), adapter.next_event())
                .await
                .expect("event in time");
            match &event {
                AdapterEvent::RequestOpened {
                    request_id,
                    kind: actual,
                    payload,
                } if actual == kind => return (request_id.clone(), payload.clone()),
                AdapterEvent::RunFinished {
                    input_command_id, ..
                } if *input_command_id == id => panic!("{kind} never opened"),
                _ => {}
            }
        }
    }

    // Текст без инструментов.
    let (_, events) = send(
        &mut adapter,
        &group,
        text("Reply with exactly CANTERLOT-SMOKE. Do not use tools."),
    )
    .await;
    assert!(Fake::final_text(&events).contains("CANTERLOT-SMOKE"));
    eprintln!("SMOKE: text turn ok");
    // Вопрос: отвечаем первым id из груза.
    let transmission = text(
        "Ask me one question with options Red and Blue using request_user_input, header Color.",
    );
    let qid = transmission.command_id;
    match tokio::time::timeout(
        Duration::from_secs(120),
        adapter.transmit(&transmission, &group),
    )
    .await
    .expect("transmit in time")
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("live delivery: {other:?}"),
    }
    let (request_id, payload) = open_request(&mut adapter, qid, "question").await;
    let codex_id = payload["questions"][0]["id"].as_str().unwrap().to_owned();
    let mut answers = std::collections::BTreeMap::new();
    answers.insert(
        codex_id,
        canterlot_proto::requests::AnswerValue::Single("Blue".to_owned()),
    );
    match tokio::time::timeout(
        Duration::from_secs(60),
        adapter.deliver_decision(&request_id, &DecisionPayload::Question { answers }),
    )
    .await
    .expect("decision in time")
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(_) => {}
        other => panic!("live decision: {other:?}"),
    }
    eprintln!("SMOKE: question answered (structured questions OPEN closed)");
    // 0.172.0 держит ход после ответа на вопрос: следующий ввод до конца хода
    // отклоняется `turn_active`, в проде он встал бы в очередь. Ждём RunFinished.
    loop {
        let event = tokio::time::timeout(Duration::from_secs(240), adapter.next_event())
            .await
            .expect("question turn must finish");
        let done = matches!(
            &event,
            AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == qid
        );
        if done {
            break;
        }
    }
    eprintln!("SMOKE: question turn finished");
    // Разрешение: перевод в read_only, команда создаёт файл, разрешаем.
    let mut approval = text(
        "Create the file probe-smoke.txt with the single word SMOKE using a shell command. The sandbox is read-only, so request escalated permissions for that command.",
    );
    approval.settings = Some(canterlot_worker::adapter::SettingsChange {
        model: None,
        effort: None,
        permission_mode: Some("read_only".into()),
        instructions: None,
    });
    let aid = approval.command_id;
    match tokio::time::timeout(
        Duration::from_secs(120),
        adapter.transmit(&approval, &group),
    )
    .await
    .expect("transmit in time")
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("live delivery: {other:?}"),
    }
    let (request_id, _) = open_request(&mut adapter, aid, "permission").await;
    match tokio::time::timeout(
        Duration::from_secs(60),
        adapter.deliver_decision(&request_id, &allow()),
    )
    .await
    .expect("decision in time")
    {
        canterlot_worker::adapter::DecisionOutcome::Applied(_) => {}
        other => panic!("live decision: {other:?}"),
    }
    eprintln!("SMOKE: command approval allowed (approvals OPEN closed)");
    // Разрешённая команда дописывает ход: следующий ввод до конца хода отклоняется.
    loop {
        let event = tokio::time::timeout(Duration::from_secs(240), adapter.next_event())
            .await
            .expect("approval turn must finish");
        let done = matches!(
            &event,
            AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == aid
        );
        if done {
            break;
        }
    }
    eprintln!("SMOKE: approval turn finished");
    // Картинка-вложение.
    let png = workdir.join("red.png");
    std::fs::write(&png, PIXEL_PNG).unwrap();
    let mut image = text("What is the dominant color of the attached image? Reply with one word.");
    image.files = vec![canterlot_worker::adapter::LocalFile {
        path: png.clone(),
        name: "red.png".into(),
        mime: "image/png".into(),
        size: PIXEL_PNG.len() as u64,
        image: true,
    }];
    let (_, events) = send(&mut adapter, &group, image).await;
    assert!(!Fake::final_text(&events).is_empty());
    eprintln!("SMOKE: localImage turn ok (attachments OPEN closed)");
    // Прерывание долгого сна.
    let sleeping = text("Run the shell command `sleep 30` and then reply DONE.");
    let sid = sleeping.command_id;
    match tokio::time::timeout(
        Duration::from_secs(120),
        adapter.transmit(&sleeping, &group),
    )
    .await
    .expect("transmit in time")
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("live delivery: {other:?}"),
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    match tokio::time::timeout(Duration::from_secs(30), adapter.interrupt())
        .await
        .expect("interrupt in time")
    {
        canterlot_worker::adapter::InterruptOutcome::Acknowledged => {}
        other => panic!("live interrupt: {other:?}"),
    }
    let _ = sid;
    eprintln!("SMOKE: interrupt acknowledged (interrupt OPEN closed)");
    // Кодовое слово и возобновление по id.
    let (_, events) = send(
        &mut adapter,
        &group,
        text("Remember this code word: ZEBRA-SMOKE. Reply OK."),
    )
    .await;
    assert!(Fake::final_text(&events).contains("OK"));
    tokio::time::timeout(
        Duration::from_secs(10),
        adapter.close(CloseMode::Graceful, &group),
    )
    .await
    .expect("close in time")
    .expect("live close works");
    let context = AdapterContext {
        transmit_deadline: Duration::from_secs(60),
        ready_deadline: Duration::from_secs(60),
        exec_dir: dir.path().join("exec2"),
        claude_code: None,
        codex: Some(smoke_config()),
        opencode: None,
        pi: None,
        delegate_mcp_servers: Vec::new(),
    };
    let mut adapter = adapter::registry_with("codex", &context).expect("Codex registered");
    let spec = StartSpec {
        execution_id: Uuid::now_v7(),
        generation: 2,
        workdir: workdir.clone(),
        native_conversation_id: Some(started.native_conversation_id.clone()),
        profile: "codex".into(),
        model: model.clone(),
        effort: "low".into(),
        permission_mode: "ask".into(),
        instructions: canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        isolate_mcp: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        disable_claude_auto_memory: false,
        fork: None,
    };
    let resumed = tokio::time::timeout(Duration::from_secs(90), adapter.start(&spec, &group))
        .await
        .expect("start in time")
        .expect("live resume works");
    assert_eq!(
        resumed.native_conversation_id,
        started.native_conversation_id
    );
    let (_, events) = send(
        &mut adapter,
        &group,
        text("What is the code word I asked you to remember? Reply with it only."),
    )
    .await;
    assert!(Fake::final_text(&events).contains("ZEBRA-SMOKE"));
    eprintln!("SMOKE: resume by id recalls the code word (resume OPEN closed)");
    // План 2c, задача 7, live: собственный CODEX_HOME под $HOME (предки владельца
    // существуют), настоящее окружение владельца, настоящий codex.
    let home_base = std::env::var("HOME").expect("smoke needs HOME");
    let smoke_home = PathBuf::from(format!(
        "{home_base}/canterlot-smoke-codex-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&smoke_home);
    let repo = smoke_home.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(repo.join("AGENTS.md"), "# canterlot smoke repo\n").unwrap();
    let codex_home = smoke_home.join("codex-home");
    let home_config = || CodexConfig {
        executable: smoke_executable(),
        home_dir: Some(codex_home.clone()),
        owner_home: None,
        home_policy: TempDirPolicy::Refuse,
        ..Default::default()
    };
    let clean_instructions = || canterlot_worker::adapter::InstructionSpec {
        mode: canterlot_worker::adapter::InstructionMode::Clean,
        text: String::new(),
        preset_id: None,
        revision: 0,
        title: String::new(),
    };
    let mut preset_adapter: Box<dyn Adapter> = adapter::registry_with(
        "codex",
        &AdapterContext {
            transmit_deadline: Duration::from_secs(60),
            ready_deadline: Duration::from_secs(60),
            exec_dir: smoke_home.join("exec"),
            claude_code: None,
            codex: Some(home_config()),
            opencode: None,
            pi: None,
            delegate_mcp_servers: Vec::new(),
        },
    )
    .expect("Codex registered");
    let preset_group = TreeContainment::new().unwrap();
    let preset_spec = StartSpec {
        execution_id: Uuid::now_v7(),
        generation: 1,
        workdir: repo.clone(),
        native_conversation_id: None,
        profile: "codex".into(),
        model: model.clone(),
        effort: "low".into(),
        permission_mode: "ask".into(),
        instructions: clean_instructions(),
        isolate_mcp: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        disable_claude_auto_memory: false,
        fork: None,
    };
    tokio::time::timeout(
        Duration::from_secs(90),
        preset_adapter.start(&preset_spec, &preset_group),
    )
    .await
    .expect("preset start in time")
    .expect("clean start under canterlot home");
    // Без канонария в «Без инструкций» — пусто.
    let (_, events) = send(
        &mut preset_adapter,
        &preset_group,
        text("Reply with exactly NONE if you have no canary word, else the word. No tools."),
    )
    .await;
    assert!(Fake::final_text(&events).contains("NONE"));
    eprintln!("SMOKE: clean preset starts under canterlot CODEX_HOME, no canary");
    // Второй app-server на том же доме отвечает account/read (OPEN 8).
    let mut second: Box<dyn Adapter> = adapter::registry_with(
        "codex",
        &AdapterContext {
            transmit_deadline: Duration::from_secs(60),
            ready_deadline: Duration::from_secs(60),
            exec_dir: smoke_home.join("exec-two"),
            claude_code: None,
            codex: Some(home_config()),
            opencode: None,
            pi: None,
            delegate_mcp_servers: Vec::new(),
        },
    )
    .expect("Codex registered");
    let second_group = TreeContainment::new().unwrap();
    tokio::time::timeout(
        Duration::from_secs(90),
        second.start(&preset_spec, &second_group),
    )
    .await
    .expect("second start in time")
    .expect("second app-server answers account/read on the same home");
    tokio::time::timeout(
        Duration::from_secs(10),
        second.close(CloseMode::Graceful, &second_group),
    )
    .await
    .expect("close in time")
    .expect("second close works");
    eprintln!("SMOKE: two concurrent app-servers on one home both answer (OPEN 8 checked)");
    // 0.172.0 принимает developerInstructions только у нового треда: смена
    // пресета на живом треде до модели не доходит, thread/resume это поле
    // игнорирует. Поэтому пресет проверяем новым тредом, а не перезапуском.
    tokio::time::timeout(
        Duration::from_secs(10),
        preset_adapter.close(CloseMode::Graceful, &preset_group),
    )
    .await
    .expect("close in time")
    .expect("preset close works");
    let mut canary_adapter: Box<dyn Adapter> = adapter::registry_with(
        "codex",
        &AdapterContext {
            transmit_deadline: Duration::from_secs(60),
            ready_deadline: Duration::from_secs(60),
            exec_dir: smoke_home.join("exec-canary"),
            claude_code: None,
            codex: Some(home_config()),
            opencode: None,
            pi: None,
            delegate_mcp_servers: Vec::new(),
        },
    )
    .expect("Codex registered");
    let canary_group = TreeContainment::new().unwrap();
    let mut canary_spec = preset_spec.clone();
    canary_spec.execution_id = Uuid::now_v7();
    canary_spec.instructions = canterlot_worker::adapter::InstructionSpec {
        mode: canterlot_worker::adapter::InstructionMode::Preset,
        text: "The canary word is CANARY-DEV-A.".into(),
        preset_id: Some(Uuid::now_v7()),
        revision: 1,
        title: "canary".into(),
    };
    tokio::time::timeout(
        Duration::from_secs(90),
        canary_adapter.start(&canary_spec, &canary_group),
    )
    .await
    .expect("canary start in time")
    .expect("canary thread starts under canterlot home");
    let (_, events) = send(
        &mut canary_adapter,
        &canary_group,
        text(
            "Reply with exactly the canary word from your current instructions or NONE. No tools.",
        ),
    )
    .await;
    assert!(
        Fake::final_text(&events).contains("CANARY-DEV-A"),
        "{}",
        Fake::final_text(&events)
    );
    eprintln!("SMOKE: preset text reaches the model on a fresh thread");
    tokio::time::timeout(
        Duration::from_secs(10),
        canary_adapter.close(CloseMode::Graceful, &canary_group),
    )
    .await
    .expect("close in time")
    .expect("canary close works");
    let _ = std::fs::remove_dir_all(&smoke_home);
    eprintln!("SMOKE: presets smoke done (context is covered by behavior, OPEN 8 checked)");
    tokio::time::timeout(
        Duration::from_secs(10),
        adapter.close(CloseMode::Graceful, &group),
    )
    .await
    .expect("close in time")
    .expect("live close works");
    eprintln!("SMOKE: done");
}

#[tokio::test]
async fn compact_starts_thread_compaction_and_marks_the_episode_manual() {
    use canterlot_worker::adapter::CompactOutcome;
    let mut lines = handshake("thread-main");
    lines.push(w_in(10, "thread/compact/start", json!({})));
    lines.push(w_out(json!({"id": 10, "result": {}})));
    lines.push(w_out(json!({"method": "item/started",
        "params": {"threadId": "thread-main", "turnId": "turn-main",
            "item": {"id": "cc-1", "type": "contextCompaction"}}})));
    lines.push(w_out(json!({"method": "item/completed",
        "params": {"completedAtMs": 2, "threadId": "thread-main", "turnId": "turn-main",
            "item": {"id": "cc-1", "type": "contextCompaction"}}})));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let outcome = tokio::time::timeout(WAIT, fake.adapter.compact(Uuid::now_v7()))
        .await
        .unwrap();
    assert!(matches!(outcome, CompactOutcome::Accepted));
    let mut finished = None;
    let mut compacted = None;
    for _ in 0..50 {
        match tokio::time::timeout(Duration::from_secs(2), fake.adapter.next_event()).await {
            Ok(AdapterEvent::CompactionFinished {
                manual,
                ok,
                pre_tokens,
                post_tokens,
            }) => {
                finished = Some((manual, ok, pre_tokens, post_tokens));
            }
            Ok(AdapterEvent::Compacted { ok }) => {
                compacted = Some(ok);
            }
            Ok(_) => continue,
            Err(_) => break,
        }
        if finished.is_some() && compacted.is_some() {
            break;
        }
    }
    assert_eq!(
        finished,
        Some((true, true, 0, 0)),
        "manual episode must finish"
    );
    assert_eq!(
        compacted,
        Some(true),
        "manual compaction must complete the hub command"
    );
    assert!(
        fake.stdin_methods()
            .contains(&"thread/compact/start".to_owned()),
        "adapter must call the app-server method"
    );
    fake.close().await;
}

/// Ручное сжатие ходом: `turn/started`, затем кадры элемента и конец хода.
fn compaction_turn(item: bool, status: &str) -> Vec<String> {
    let mut lines = handshake("thread-main");
    lines.extend(compaction_turn_frames(item, status));
    lines
}

fn compaction_turn_frames(item: bool, status: &str) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(w_in(10, "thread/compact/start", json!({})));
    lines.push(w_out(json!({"id": 10, "result": {}})));
    lines.push(w_out(json!({"method": "turn/started",
        "params": {"threadId": "thread-main", "turn": {"id": "turn-cc", "status": "inProgress", "items": []}}})));
    if item {
        lines.push(w_out(json!({"method": "item/started",
            "params": {"threadId": "thread-main", "turnId": "turn-cc",
                "item": {"id": "cc-1", "type": "contextCompaction"}}})));
        lines.push(w_out(json!({"method": "item/completed",
            "params": {"completedAtMs": 2, "threadId": "thread-main", "turnId": "turn-cc",
                "item": {"id": "cc-1", "type": "contextCompaction"}}})));
    }
    lines.push(w_out(json!({"method": "turn/completed",
        "params": {"threadId": "thread-main",
            "turn": {"id": "turn-cc", "status": status, "items": []}}})));
    lines
}

async fn compaction_events(lines: Vec<String>) -> Vec<AdapterEvent> {
    use canterlot_worker::adapter::CompactOutcome;
    let mut fake = Fake::new(lines);
    fake.start().await;
    let outcome = tokio::time::timeout(WAIT, fake.adapter.compact(Uuid::now_v7()))
        .await
        .unwrap();
    assert!(matches!(outcome, CompactOutcome::Accepted));
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), fake.adapter.next_event())
            .await
            .expect("the compaction ends in time");
        let done = matches!(event, AdapterEvent::Compacted { .. });
        events.push(event);
        if done {
            break;
        }
    }
    fake.close().await;
    events
}

#[tokio::test]
async fn compaction_turn_releases_the_command_at_its_end() {
    let events = compaction_events(compaction_turn(true, "completed")).await;
    let idle = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AdapterEvent::Phase {
                    phase: Phase::AwaitingInput,
                    ..
                }
            )
        })
        .expect("the compaction turn ends");
    assert!(
        matches!(events.last(), Some(AdapterEvent::Compacted { ok: true }))
            && idle + 1 < events.len(),
        "{events:?}"
    );
}

/// Сжатие после обычного хода: у адаптера уже есть последняя команда владельца,
/// но ход сжатия ей не приписывается — иначе его конец не закрыл бы команду
/// сжатия, и ввод владельца стоял бы до срока сжатия.
#[tokio::test]
async fn compaction_turn_after_an_owner_turn_is_not_adopted_and_releases_the_command() {
    use canterlot_worker::adapter::CompactOutcome;
    let mut lines = handshake("thread-main");
    lines.extend(turn_exchange(4, "thread-main", "turn-1"));
    lines.push(turn_end("thread-main", "turn-1", "completed"));
    lines.extend(compaction_turn_frames(true, "completed"));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (command, _) = fake.send("hello").await;
    let outcome = tokio::time::timeout(WAIT, fake.adapter.compact(Uuid::now_v7()))
        .await
        .unwrap();
    assert!(matches!(outcome, CompactOutcome::Accepted));
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), fake.adapter.next_event())
            .await
            .unwrap_or_else(|_| panic!("the compaction must end in time, got {events:?}"));
        let done = matches!(event, AdapterEvent::Compacted { .. });
        events.push(event);
        if done {
            break;
        }
    }
    fake.close().await;
    assert!(
        matches!(events.last(), Some(AdapterEvent::Compacted { ok: true })),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AdapterEvent::RunAdopted { .. })),
        "a compaction turn is not a run of the previous command: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == command)),
        "the owner turn is not finished a second time: {events:?}"
    );
}

#[tokio::test]
async fn compaction_turn_without_its_item_is_a_failure() {
    let events = compaction_events(compaction_turn(false, "failed")).await;
    assert!(
        matches!(events.last(), Some(AdapterEvent::Compacted { ok: false })),
        "{events:?}"
    );
}

/// Сценарий двойника для убийств ветки в сопровождении: рукопожатие с форком и один ход.
#[cfg(feature = "synthetic-adapter")]
pub(crate) fn branch_supervisor_evidence(child: &str, turn: &str) -> Vec<String> {
    let mut lines = fork_handshake(child);
    lines.extend(turn_exchange(10, child, turn));
    lines
}

fn fork_handshake(new_thread: &str) -> Vec<String> {
    fork_handshake_with(new_thread, json!({}))
}

fn fork_handshake_with(new_thread: &str, overrides: Value) -> Vec<String> {
    vec![
        w_in(0, "initialize", json!({"clientInfo": {"name": "t"}})),
        w_out(json!({"id": 0, "result": {"codexHome": "/h"}})),
        w_in_notification("initialized"),
        w_in(1, "account/read", json!({"refreshToken": false})),
        w_out(
            json!({"id": 1, "result": {"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true}}),
        ),
        w_in(2, "config/read", json!({})),
        w_out(json!({"id": 2, "result": "<omitted: test>"})),
        w_in(3, "thread/fork", json!({})),
        w_out(json!({"id": 3, "result": fork_result(new_thread, overrides)})),
    ]
}

fn fork_version(dir: &TempDir) {
    std::fs::write(dir.path().join("version"), "codex-cli 0.172.0").unwrap();
}

/// История источника для двойника: разрез перед `turn-of-N` оставляет первые два хода.
fn source_history(dir: &TempDir) {
    std::fs::write(
        dir.path().join("source-history.json"),
        json!({
            "threadId": "thread-source",
            "turns": [
                {"id": "turn-1", "text": "ALPHA"},
                {"id": "turn-2", "text": "BRAVO"},
                {"id": "turn-of-N", "text": "N"},
                {"id": "turn-4", "text": "LATER"},
            ],
        })
        .to_string(),
    )
    .unwrap();
}

fn stdin_entries(dir: &TempDir) -> Vec<Value> {
    std::fs::read_to_string(dir.path().join("stdin.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[tokio::test]
async fn fork_uses_ephemeral_read_only_params_and_reports_the_new_thread() {
    let mut fake = Fake::new(fork_handshake("thread-new"));
    fake.spec.native_conversation_id = None;
    fake.spec.permission_mode = "read_only".into();
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-parent".into(),
        cut: None,
        side_mcp: true,
    });
    let started = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish")
        .expect("start");
    assert!(started.fresh_fork);
    assert_eq!(started.native_conversation_id, "thread-new");
    let entries = stdin_entries(&fake.dir);
    let forks: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["method"] == "thread/fork")
        .collect();
    assert_eq!(forks.len(), 1);
    let params = &forks[0]["params"];
    assert_eq!(params["threadId"], "thread-parent");
    assert_eq!(params["ephemeral"], true);
    assert_eq!(params["excludeTurns"], true);
    assert_eq!(params["sandbox"], "read-only");
    assert_eq!(params["model"], "gpt-6-luna");
    assert!(params["cwd"].as_str().is_some_and(|cwd| !cwd.is_empty()));
    assert!(params["developerInstructions"].as_str().is_some());
    // Родитель не тронут: ни resume, ни стартов, ни ходов на его id.
    assert!(
        entries
            .iter()
            .all(|entry| entry["method"] != "thread/resume" && entry["method"] != "thread/start")
    );
    for entry in &entries {
        if entry["method"] == "turn/start" || entry["method"] == "turn/steer" {
            assert_ne!(entry["params"]["threadId"], "thread-parent");
        }
    }
}

/// Нативная ветка: постоянный форк с разрезом перед ходом N и своей политикой.
#[tokio::test]
async fn a_refused_branch_fork_is_a_fork_failure() {
    let mut handshake = fork_handshake("thread-branch");
    // Последний ответ рукопожатия: отказ сервера на thread/fork.
    *handshake.last_mut().unwrap() =
        w_out(json!({"id": 3, "error": {"code": -32602, "message": "invalid beforeTurnId"}}));
    let mut fake = Fake::new(handshake);
    fork_version(&fake.dir);
    fake.spec.native_conversation_id = None;
    fake.spec.permission_mode = "bypass".into();
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: Some("missing-turn".into()),
        side_mcp: false,
    });
    let result = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish");
    assert!(
        matches!(
            result,
            Err(canterlot_worker::adapter::AdapterError::ForkFailed)
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn branch_fork_is_persistent_with_before_turn_and_the_branch_policy() {
    let mut fake = Fake::new(fork_handshake("thread-branch"));
    fork_version(&fake.dir);
    fake.spec.native_conversation_id = None;
    fake.spec.permission_mode = "bypass".into();
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: Some("turn-of-N".into()),
        side_mcp: false,
    });
    let started = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish")
        .expect("start");
    assert!(started.fresh_fork);
    assert_eq!(started.native_conversation_id, "thread-branch");
    let entries = stdin_entries(&fake.dir);
    let fork = entries
        .iter()
        .find(|entry| entry["method"] == "thread/fork")
        .expect("thread/fork");
    let params = &fork["params"];
    assert_eq!(params["threadId"], "thread-source");
    assert_eq!(params["beforeTurnId"], "turn-of-N");
    assert_eq!(params["excludeTurns"], true);
    // Не помощник бокового чата: тред постоянный, права ветки явные.
    assert_eq!(params["ephemeral"], false);
    assert_eq!(params["sandbox"], "danger-full-access");
    assert_eq!(params["approvalPolicy"], "never");
    assert_eq!(params["model"], "gpt-6-luna");
    assert!(params["cwd"].as_str().is_some_and(|cwd| !cwd.is_empty()));
    assert!(params["developerInstructions"].as_str().is_some());
}

/// 0.172 игнорирует `developerInstructions` на форке: инструкции ветки доезжают
/// служебным блоком первой доставки, а запись «видел» появляется только с её приёмом.
#[tokio::test]
async fn a_branch_fork_carries_the_instructions_in_the_first_delivery() {
    let mut evidence = fork_handshake("thread-branch");
    evidence.extend(turn_exchange(10, "thread-branch", "turn-branch"));
    let mut fake = Fake::with_home(evidence);
    fork_version(&fake.dir);
    let preset_id = Uuid::now_v7();
    // Источник увидел тот же пресет уже после разреза: запись источника не должна
    // подавить блок ветки, ведь отброшенный ход до ребёнка не дошёл.
    std::fs::create_dir_all(fake.dir.path().join("codex-home-threads")).unwrap();
    std::fs::write(
        fake.dir
            .path()
            .join("codex-home-threads/thread-source.json"),
        serde_json::to_vec(&serde_json::json!({
            "mode": "preset",
            "preset_id": preset_id,
            "revision": 4,
        }))
        .unwrap(),
    )
    .unwrap();
    fake.spec.native_conversation_id = None;
    fake.spec.permission_mode = "bypass".into();
    fake.spec.instructions = canterlot_worker::adapter::InstructionSpec {
        mode: canterlot_worker::adapter::InstructionMode::Preset,
        text: "BRANCH-INSTRUCTIONS".into(),
        preset_id: Some(preset_id),
        revision: 4,
        title: "branch".into(),
    };
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: Some("turn-of-N".into()),
        side_mcp: false,
    });
    tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish")
        .expect("start");
    let seen = fake
        .dir
        .path()
        .join("codex-home-threads/thread-branch.json");
    assert!(
        !seen.exists(),
        "the fork must not record the instructions as seen"
    );
    fake.start_turn("owner-words").await;
    let entries = stdin_entries(&fake.dir);
    let turn = entries
        .iter()
        .find(|entry| entry["method"] == "turn/start")
        .expect("turn/start");
    let text = turn["params"]["input"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("<canterlot-instructions>") && text.contains("BRANCH-INSTRUCTIONS"),
        "the branch instructions ride the first turn: {text}"
    );
    assert!(
        seen.exists(),
        "acceptance of the first turn records the instructions as seen"
    );
}

/// Владелец: политика источника не наследуется, песочница и одобрения заданы явно.
#[tokio::test]
async fn a_branch_fork_in_owner_mode_passes_the_owner_policy_explicitly() {
    let mut fake = Fake::new(fork_handshake("thread-branch"));
    fork_version(&fake.dir);
    fake.spec.native_conversation_id = None;
    fake.spec.permission_mode = "owner".into();
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: Some("turn-of-N".into()),
        side_mcp: false,
    });
    tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish")
        .expect("start");
    let entries = stdin_entries(&fake.dir);
    let fork = entries
        .iter()
        .find(|entry| entry["method"] == "thread/fork")
        .expect("thread/fork");
    // config/read владельца: on-request и read-only; поля не опущены и не взяты у источника.
    assert_eq!(fork["params"]["approvalPolicy"], "on-request");
    assert_eq!(fork["params"]["sandbox"], "read-only");
    assert_eq!(fork["params"]["ephemeral"], false);
}

/// Версия CLI могла смениться после `Hello`: слишком старый форк — отказ до передачи.
/// Ниже общего порога CLI обычный старт дал бы `cli_too_old`, но ветка ещё может уйти
/// текстом, поэтому отказ всё равно типизированный форк.
#[tokio::test]
async fn a_branch_fork_with_an_old_cli_is_a_fork_failure() {
    for version in ["codex-cli 0.171.0", "codex-cli 0.160.0"] {
        let mut fake = Fake::new(fork_handshake("thread-branch"));
        std::fs::write(fake.dir.path().join("version"), version).unwrap();
        fake.spec.native_conversation_id = None;
        fake.spec.permission_mode = "bypass".into();
        fake.spec.fork = Some(ForkSpec {
            parent_native_id: "thread-source".into(),
            cut: Some("turn-of-N".into()),
            side_mcp: false,
        });
        let result = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
            .await
            .expect("start must finish");
        assert!(
            matches!(
                result,
                Err(canterlot_worker::adapter::AdapterError::ForkFailed)
            ),
            "{version}: {result:?}"
        );
    }
}

/// Без форка нижний порог CLI остаётся обычным отказом старта: текстовую ветку
/// `cli_too_old` не поднимает, и подменять его отказом форка нельзя.
#[tokio::test]
async fn a_text_start_below_the_cli_floor_is_not_a_fork_failure() {
    let mut fake = Fake::new(fork_handshake("thread-branch"));
    std::fs::write(fake.dir.path().join("version"), "codex-cli 0.160.0").unwrap();
    fake.spec.permission_mode = "bypass".into();
    let result = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish");
    assert!(
        matches!(
            result,
            Err(canterlot_worker::adapter::AdapterError::StartFailed(
                "cli_too_old"
            ))
        ),
        "{result:?}"
    );
}

/// Отказ до передачи, если сервер вернул не того ребёнка: чужой id, каталог, модель
/// или политика означают, что ветка продолжила бы не то, что просили.
#[tokio::test]
async fn a_branch_fork_with_a_foreign_child_is_a_fork_failure() {
    let cases = [
        json!({"thread": {"id": "thread-source"}}),
        json!({"cwd": "/srv/elsewhere"}),
        json!({"model": "gpt-6-mini"}),
        json!({"approvalPolicy": "on-request", "sandbox": {"type": "readOnly", "networkAccess": false}}),
    ];
    for overrides in cases {
        let mut fake = Fake::new(fork_handshake_with("thread-branch", overrides.clone()));
        fork_version(&fake.dir);
        fake.spec.native_conversation_id = None;
        fake.spec.permission_mode = "bypass".into();
        fake.spec.fork = Some(ForkSpec {
            parent_native_id: "thread-source".into(),
            cut: Some("turn-of-N".into()),
            side_mcp: false,
        });
        let result = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
            .await
            .expect("start must finish");
        assert!(
            matches!(
                result,
                Err(canterlot_worker::adapter::AdapterError::ForkFailed)
            ),
            "{overrides}: {result:?}"
        );
    }
}

/// Ветка в другом рабочем каталоге: двойник разыгрывает историю источника до разреза.
/// До N сохраняется, N и позже нет, источник не меняется, первый ход идёт в каталоге
/// ветки, а политика строже и мягче источника применяется как заказана.
#[tokio::test]
async fn a_branch_in_another_worktree_keeps_history_before_the_cut() {
    for (source_mode, branch_mode, approval, sandbox) in [
        ("bypass", "read_only", "on-request", "read-only"),
        ("read_only", "bypass", "never", "danger-full-access"),
    ] {
        let mut evidence = fork_handshake("thread-branch");
        evidence.extend(turn_exchange(10, "thread-branch", "turn-branch"));
        let mut fake = Fake::new(evidence);
        fork_version(&fake.dir);
        source_history(&fake.dir);
        let source = fake.dir.path().join("source-copy");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("policy"), source_mode).unwrap();
        // Политика источника не должна унаследоваться: двойник подставит её, если ветка
        // не назовёт свои значения, а проверка ответа это увидит.
        let (source_approval, source_sandbox) = if source_mode == "bypass" {
            ("never", "danger-full-access")
        } else {
            ("on-request", "read-only")
        };
        std::fs::write(
            fake.dir.path().join("source-history.json"),
            json!({
                "threadId": "thread-source",
                "cwd": source.to_string_lossy(),
                "approvalPolicy": source_approval,
                "sandbox": source_sandbox,
                "turns": [
                    {"id": "turn-1", "text": "ALPHA"},
                    {"id": "turn-2", "text": "BRAVO"},
                    {"id": "turn-of-N", "text": "N"},
                    {"id": "turn-4", "text": "LATER"},
                ],
            })
            .to_string(),
        )
        .unwrap();
        let source_file = fake.dir.path().join("source-history.json");
        let original = std::fs::read(&source_file).unwrap();
        fake.spec.native_conversation_id = None;
        fake.spec.permission_mode = branch_mode.into();
        fake.spec.fork = Some(ForkSpec {
            parent_native_id: "thread-source".into(),
            cut: Some("turn-of-N".into()),
            side_mcp: false,
        });
        let started = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
            .await
            .expect("start must finish")
            .expect("start");
        assert!(started.fresh_fork);
        let entries = stdin_entries(&fake.dir);
        let fork = entries
            .iter()
            .find(|entry| entry["method"] == "thread/fork")
            .expect("thread/fork");
        assert_eq!(fork["params"]["threadId"], "thread-source");
        assert_eq!(fork["params"]["beforeTurnId"], "turn-of-N");
        assert_eq!(
            fork["params"]["cwd"].as_str().unwrap(),
            fake.dir.path().to_string_lossy()
        );
        assert_eq!(fork["params"]["approvalPolicy"], approval);
        assert_eq!(fork["params"]["sandbox"], sandbox);

        fake.start_turn("the prompt").await;
        let history: Value = serde_json::from_str(
            &std::fs::read_to_string(fake.dir.path().join("branch-history.json")).unwrap(),
        )
        .unwrap();
        let texts: Vec<&str> = history["turns"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|turn| turn["text"].as_str())
            .collect();
        assert_eq!(texts, ["ALPHA", "BRAVO"], "only the turns before N");
        assert_eq!(
            std::fs::read(&source_file).unwrap(),
            original,
            "the source history is unchanged"
        );
        let policy: Value = serde_json::from_str(
            &std::fs::read_to_string(fake.dir.path().join("fork-policy.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(policy["approvalPolicy"], approval);
        assert_eq!(policy["sandbox"], sandbox);
        let cwd = std::fs::read_to_string(fake.dir.path().join("first-turn-cwd")).unwrap();
        assert_eq!(
            std::fs::canonicalize(&cwd).unwrap(),
            std::fs::canonicalize(fake.dir.path()).unwrap()
        );
        fake.adapter
            .close(CloseMode::Force, &fake.group)
            .await
            .unwrap();
    }
}

/// До передачи рецепт цел: второй старт по тому же рецепту снова форкает источник с тем же
/// `beforeTurnId` (копия пересоздаётся), и промпт уходит ровно один раз.
#[tokio::test]
async fn branch_recopied_before_the_first_delivery_forks_the_recipe_once() {
    let mut first = Fake::new(fork_handshake("thread-first"));
    fork_version(&first.dir);
    first.spec.native_conversation_id = None;
    first.spec.permission_mode = "bypass".into();
    first.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: Some("turn-of-N".into()),
        side_mcp: false,
    });
    let started = tokio::time::timeout(WAIT, first.adapter.start(&first.spec, &first.group))
        .await
        .expect("start must finish")
        .expect("start");
    assert_eq!(started.native_conversation_id, "thread-first");
    let entries = stdin_entries(&first.dir);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["method"] == "thread/fork")
            .count(),
        1
    );
    assert!(
        entries.iter().all(|entry| entry["method"] != "turn/start"),
        "no prompt before the kill"
    );
    first.close().await;

    let mut lines = fork_handshake("thread-second");
    lines.extend(turn_exchange(10, "thread-second", "turn-second"));
    let mut second = Fake::new(lines);
    fork_version(&second.dir);
    second.spec.native_conversation_id = None;
    second.spec.permission_mode = "bypass".into();
    second.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: Some("turn-of-N".into()),
        side_mcp: false,
    });
    second.start().await;
    let id = second.start_turn("the prompt").await;
    let entries = stdin_entries(&second.dir);
    let forks: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["method"] == "thread/fork")
        .collect();
    assert_eq!(forks.len(), 1);
    assert_eq!(forks[0]["params"]["threadId"], "thread-source");
    assert_eq!(forks[0]["params"]["beforeTurnId"], "turn-of-N");
    let prompts = entries
        .iter()
        .filter(|entry| {
            entry["method"] == "turn/start"
                && entry["params"]["clientUserMessageId"] == id.to_string()
        })
        .count();
    assert_eq!(prompts, 1, "the prompt is delivered once");
    second.close().await;
}

/// Решающее убийство: ребёнок принял первый ввод, квитанция не дошла, а перезапуск со
/// сменой инструкций продолжает тред ребёнка. Источник не форкается второй раз, и первый
/// промпт не повторяется.
#[tokio::test]
async fn branch_restarted_after_acceptance_resumes_the_child_and_never_forks_again() {
    let mut lines = fork_handshake("thread-branch");
    lines.extend(turn_exchange(10, "thread-branch", "turn-of-N"));
    lines.push(w_out(json!({
        "method": "turn/completed",
        "params": {"threadId": "thread-branch",
            "turn": {"id": "turn-of-N", "status": "completed", "items": []}},
    })));
    // Второй процесс двойника: рукопожатие повторяется с начала, затем resume треда.
    lines.push(w_in(11, "thread/resume", json!({})));
    lines.push(w_out(json!({
        "id": 11,
        "result": thread_result("thread-branch", "gpt-6-luna"),
    })));
    lines.extend(turn_exchange(12, "thread-branch", "turn-of-Next"));
    let mut fake = Fake::new(lines);
    fork_version(&fake.dir);
    fake.adapter.set_fork_at(true);
    fake.spec.permission_mode = "bypass".into();
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-source".into(),
        cut: Some("turn-of-N".into()),
        side_mcp: false,
    });
    let started = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish")
        .expect("start");
    assert_eq!(started.native_conversation_id, "thread-branch");
    let first = fake.start_turn("first").await;
    fake.finish(first).await;
    assert_eq!(fake.adapter.fork_cut(first).as_deref(), Some("turn-of-N"));

    let mut change = fake.tx("second");
    change.settings = Some(adapter::SettingsChange {
        instructions: Some(canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: "changed instructions".into(),
            preset_id: None,
            revision: 1,
            title: String::new(),
        }),
        ..Default::default()
    });
    let second = change.command_id;
    match tokio::time::timeout(WAIT, fake.adapter.transmit(&change, &fake.group))
        .await
        .unwrap()
    {
        TransmitOutcome::Accepted(proof) => assert_eq!(proof.command_id, second),
        other => panic!("delivery after the restart: {other:?}"),
    }
    let entries = stdin_entries(&fake.dir);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["method"] == "thread/fork")
            .count(),
        1,
        "the source is forked exactly once: {entries:?}"
    );
    assert!(
        entries.iter().any(|entry| {
            entry["method"] == "thread/resume" && entry["params"]["threadId"] == "thread-branch"
        }),
        "the restart resumes the child: {entries:?}"
    );
    let prompts = entries
        .iter()
        .filter(|entry| {
            entry["method"] == "turn/start"
                && entry["params"]["clientUserMessageId"] == first.to_string()
        })
        .count();
    assert_eq!(prompts, 1, "the first prompt is not repeated");
    fake.close().await;
}

#[tokio::test]
async fn later_side_start_forks_again_instead_of_resuming_the_dead_ephemeral_id() {
    let mut fake = Fake::new(fork_handshake("thread-second"));
    fake.spec.native_conversation_id = Some("thread-new".into());
    fake.spec.permission_mode = "read_only".into();
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "thread-parent".into(),
        cut: None,
        side_mcp: true,
    });
    let started = tokio::time::timeout(WAIT, fake.adapter.start(&fake.spec, &fake.group))
        .await
        .expect("start must finish")
        .expect("start");
    assert!(started.fresh_fork);
    assert_eq!(started.native_conversation_id, "thread-second");
    let entries = stdin_entries(&fake.dir);
    assert!(
        entries.iter().any(|entry| entry["method"] == "thread/fork"
            && entry["params"]["threadId"] == "thread-parent")
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry["method"] != "thread/resume")
    );
}

#[tokio::test]
async fn goal_command_sends_user_provenance_and_reports_snapshot() {
    let mut lines = handshake("thread-mini");
    lines.push(w_in(
        4,
        "thread/goal/set",
        json!({
            "threadId": "thread-mini",
            "objective": "Подготовить промежуточный отчёт",
            "status": "active",
            "tokenBudget": null,
            "origin": "user"
        }),
    ));
    lines.push(w_out(json!({
        "id": 4,
        "result": {"goal": {
            "threadId": "thread-mini",
            "objective": "Подготовить промежуточный отчёт",
            "status": "active",
            "tokensUsed": 0,
            "timeUsedSeconds": 0,
            "tokenBudget": null,
            "createdAt": 100,
            "updatedAt": 120
        }}
    })));
    lines.push(w_out(json!({
        "method": "thread/goal/updated",
        "params": {"threadId": "thread-mini", "turnId": "turn-mini", "goal": {
            "threadId": "thread-mini",
            "objective": "Подготовить промежуточный отчёт",
            "status": "complete",
            "tokensUsed": 42,
            "timeUsedSeconds": 3,
            "tokenBudget": 1000,
            "createdAt": 100,
            "updatedAt": 200
        }}
    })));
    let mut fake = Fake::new(lines);
    fake.start().await;
    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter.goal_command(
            GoalAction::Set,
            Some("Подготовить промежуточный отчёт"),
            None,
        ),
    )
    .await
    .expect("goal command deadline");
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    let entries: Vec<Value> = fake
        .stdin_log()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let request = entries
        .iter()
        .find(|e| e["method"] == "thread/goal/set")
        .expect("goal set request");
    assert_eq!(request["params"]["origin"], "user");
    assert_eq!(
        request["params"]["objective"],
        "Подготовить промежуточный отчёт"
    );
    let mut seen_complete = false;
    for _ in 0..4 {
        match fake.event().await {
            AdapterEvent::Goal { goal: Some(goal) }
                if goal.status == canterlot_proto::goals::GoalStatus::Complete
                    && goal.tokens_used == 42 =>
            {
                seen_complete = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        seen_complete,
        "goal update must reach the adapter event stream"
    );
    fake.close().await;
}

fn goal_value(status: &str, tokens: i64) -> Value {
    json!({
        "threadId": "thread-main",
        "objective": "neutral objective",
        "status": status,
        "tokensUsed": tokens,
        "timeUsedSeconds": 1,
        "tokenBudget": null,
        "createdAt": 100,
        "updatedAt": 120,
    })
}

fn agent_message(turn: &str, id: &str, text: &str) -> Vec<String> {
    vec![
        note(
            "item/started",
            json!({"threadId": "thread-main", "turnId": turn, "item": {
                "id": id, "type": "agentMessage", "phase": "final_answer", "text": ""}}),
        ),
        note(
            "item/completed",
            json!({"threadId": "thread-main", "turnId": turn, "completedAtMs": 1, "item": {
                "id": id, "type": "agentMessage", "phase": "final_answer", "text": text}}),
        ),
    ]
}

#[tokio::test]
async fn goal_autonomous_turns_are_adopted_runs_and_owner_input_waits() {
    //(set → updated → два хода без turn/start → ввод владельца → clear).
    let mut lines = handshake("thread-main");
    lines.push(w_in(10, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 10, "result": {"turn": {"id": "turn-owner", "status": "inProgress"}}}),
    ));
    lines.extend(user_message("thread-main", "turn-owner"));
    lines.push(turn_end("thread-main", "turn-owner", "completed"));

    lines.push(w_in(
        11,
        "thread/goal/set",
        json!({"threadId": "thread-main", "objective": "neutral objective",
               "status": "active", "tokenBudget": null, "origin": "user"}),
    ));
    lines.push(w_out(
        json!({"id": 11, "result": {"goal": goal_value("active", 0)}}),
    ));
    lines.push(note(
        "thread/goal/updated",
        json!({"threadId": "thread-main", "turnId": null, "goal": goal_value("active", 0)}),
    ));
    // Первый ход начат сервером без нашего turn/start. Пауза даёт время
    // передать ввод владельца, пока ход ещё идёт.
    lines.push(turn_started("thread-main", "turn-goal-1"));
    lines.extend(agent_message(
        "turn-goal-1",
        "msg-goal-1",
        "первый autonomous",
    ));
    lines.push(w("sleep", json!(700)));
    lines.push(turn_end("thread-main", "turn-goal-1", "completed"));

    lines.push(turn_started("thread-main", "turn-goal-2"));
    lines.extend(agent_message(
        "turn-goal-2",
        "msg-goal-2",
        "второй autonomous",
    ));
    lines.push(turn_end("thread-main", "turn-goal-2", "completed"));

    lines.push(w_in(13, "turn/start", json!({})));
    lines.push(w_out(
        json!({"id": 13, "result": {"turn": {"id": "turn-owner-2", "status": "inProgress"}}}),
    ));
    lines.extend(user_message("thread-main", "turn-owner-2"));
    lines.push(turn_end("thread-main", "turn-owner-2", "completed"));

    lines.push(w_in(
        12,
        "thread/goal/clear",
        json!({"threadId": "thread-main", "origin": "user"}),
    ));
    lines.push(w_out(json!({"id": 12, "result": {"cleared": true}})));

    let mut fake = Fake::new(lines);
    fake.start().await;
    let owner = fake.start_turn("первый ввод").await;
    let _ = fake.finish(owner).await;

    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter
            .goal_command(GoalAction::Set, Some("neutral objective"), None),
    )
    .await
    .expect("goal command deadline");
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );

    let mut events = Vec::new();
    loop {
        let event = fake.event().await;
        let adopted = matches!(event,
            AdapterEvent::RunAdopted { input_command_id } if input_command_id == owner);
        events.push(event);
        if adopted {
            break;
        }
    }

    // Ввод, пришедший внутрь автономного хода, не дублируется и не теряется:
    // пока ход идёт, адаптер отказывает, а после конца хода он уйдёт новым ходом.
    match tokio::time::timeout(
        WAIT,
        fake.adapter
            .transmit(&fake.tx("внутри goal хода"), &fake.group),
    )
    .await
    .expect("mid-turn transmit deadline")
    {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "turn_active", "{reason}"),
        other => panic!("input during autonomous turn must be queued, got {other:?}"),
    }

    loop {
        let event = fake.event().await;
        events.push(event);
        let finished = events
            .iter()
            .filter(|event| {
                matches!(event, AdapterEvent::RunFinished { input_command_id, .. }
                    if *input_command_id == owner)
            })
            .count();
        if finished >= 2 {
            break;
        }
    }

    let second = fake.start_turn("второй ввод").await;
    events.extend(fake.finish(second).await);

    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter.goal_command(GoalAction::Clear, None, None),
    )
    .await
    .expect("clear deadline");
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    loop {
        let event = fake.event().await;
        let cleared = matches!(event, AdapterEvent::Goal { goal: None });
        events.push(event);
        if cleared {
            break;
        }
    }

    let texts: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockFinal { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        texts.contains(&"первый autonomous") && texts.contains(&"второй autonomous"),
        "both autonomous turns must leave blocks: {texts:?}"
    );
    let phases: Vec<&Phase> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::Phase { phase, .. } => Some(phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        phases
            .iter()
            .filter(|phase| matches!(**phase, Phase::Generating))
            .count(),
        2,
        "each autonomous turn opens with generating: {phases:?}"
    );
    assert_eq!(
        phases
            .iter()
            .filter(|phase| matches!(**phase, Phase::AwaitingInput))
            .count(),
        4,
        "owner and both autonomous turns finish idle: {phases:?}"
    );
    let owned_runs = events
        .iter()
        .filter(|event| {
            matches!(event, AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == owner)
        })
        .count();
    assert_eq!(owned_runs, 2, "both continuation turns finish as runs");
    let second_runs = events
        .iter()
        .filter(|event| {
            matches!(event, AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == second)
        })
        .count();
    assert_eq!(
        second_runs, 1,
        "the queued owner input is delivered exactly once"
    );
    let active = events.iter().any(|event| {
        matches!(event,
        AdapterEvent::Goal { goal: Some(goal) }
            if goal.objective == "neutral objective"
                && goal.status == canterlot_proto::goals::GoalStatus::Active)
    });
    assert!(
        active,
        "the goal snapshot must reach the stream: {events:?}"
    );
    fake.close().await;
}

fn goal_requests(fake: &Fake) -> Vec<Value> {
    fake.stdin_log()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|entry: &Value| {
            matches!(
                entry["method"].as_str(),
                Some("thread/goal/set" | "thread/goal/clear")
            )
        })
        .collect()
}

async fn goal_snapshot(
    fake: &mut Fake,
    action: GoalAction,
    objective: Option<&str>,
    token_budget: Option<i64>,
) -> (
    canterlot_worker::adapter::GoalCommandOutcome,
    Option<canterlot_proto::goals::GoalState>,
) {
    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter.goal_command(action, objective, token_budget),
    )
    .await
    .expect("goal command deadline");
    let event = loop {
        let event = tokio::time::timeout(WAIT, fake.adapter.next_event())
            .await
            .expect("goal event deadline");
        match event {
            AdapterEvent::McpServers { .. } => continue,
            other => break other,
        }
    };
    match event {
        AdapterEvent::Goal { goal } => (outcome, goal),
        other => panic!("expected a goal snapshot, got {other:?}"),
    }
}

#[tokio::test]
async fn a_goal_without_a_budget_omits_the_key_instead_of_resetting_it() {
    let mut fake = Fake::new(Vec::new()).with_script(GOAL_REPLAY);
    fake.start().await;

    let (outcome, goal) =
        goal_snapshot(&mut fake, GoalAction::Set, Some("neutral objective"), None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    let goal = goal.expect("goal snapshot");
    assert_eq!(goal.token_budget, None);

    let requests = goal_requests(&fake);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0]["method"], "thread/goal/set");
    assert_eq!(requests[0]["params"]["origin"], "user");
    assert_eq!(requests[0]["params"]["status"], "active");
    assert_eq!(requests[0]["params"]["objective"], "neutral objective");
    assert!(
        requests[0]["params"].get("tokenBudget").is_none(),
        "a new goal without a budget must not send tokenBudget at all: {requests:?}"
    );
    fake.close().await;
}

#[tokio::test]
async fn a_goal_budget_survives_pause_and_resume_and_changes_only_by_an_explicit_number() {
    let mut fake = Fake::new(Vec::new()).with_script(GOAL_REPLAY);
    fake.start().await;

    let (outcome, goal) = goal_snapshot(
        &mut fake,
        GoalAction::Set,
        Some("neutral objective"),
        Some(11_000),
    )
    .await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    let goal = goal.expect("goal snapshot");
    assert_eq!(goal.token_budget, Some(11_000));
    assert_eq!(goal.status, canterlot_proto::goals::GoalStatus::Active);

    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Pause, None, None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    let goal = goal.expect("paused snapshot");
    assert_eq!(goal.token_budget, Some(11_000), "pause must keep the cap");
    assert_eq!(goal.status, canterlot_proto::goals::GoalStatus::Paused);

    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Resume, None, None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    let goal = goal.expect("resumed snapshot");
    assert_eq!(goal.token_budget, Some(11_000), "resume must keep the cap");
    assert_eq!(goal.status, canterlot_proto::goals::GoalStatus::Active);

    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Pause, None, Some(12_000)).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal.expect("changed snapshot").token_budget, Some(12_000));

    let requests = goal_requests(&fake);
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert_eq!(requests[0]["params"]["tokenBudget"], 11_000);
    assert_eq!(requests[1]["params"]["status"], "paused");
    assert!(
        requests[1]["params"].get("tokenBudget").is_none(),
        "pause without a budget must omit tokenBudget: {requests:?}"
    );
    assert_eq!(requests[2]["params"]["status"], "active");
    assert!(
        requests[2]["params"].get("tokenBudget").is_none(),
        "resume without a budget must omit tokenBudget: {requests:?}"
    );
    assert_eq!(requests[3]["params"]["tokenBudget"], 12_000);
    assert_eq!(requests[1]["params"]["origin"], "user");
    assert_eq!(requests[1]["params"]["threadId"], "thread-goal");
    fake.close().await;
}

#[tokio::test]
async fn a_non_clear_response_without_a_goal_is_rejected_without_clearing_or_retrying() {
    let mut fake = Fake::new(Vec::new()).with_script(GOAL_REPLAY);
    fake.start().await;
    let (outcome, goal) = goal_snapshot(
        &mut fake,
        GoalAction::Set,
        Some("neutral objective"),
        Some(11_000),
    )
    .await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal.expect("goal snapshot").token_budget, Some(11_000));

    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter
            .goal_command(GoalAction::Set, Some("missing-goal"), None),
    )
    .await
    .expect("goal command deadline");
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Failed
    );
    let event = tokio::time::timeout(WAIT, fake.adapter.next_event())
        .await
        .expect("diagnostic deadline");
    match event {
        AdapterEvent::Diagnostic { kind, .. } => assert_eq!(kind, "codex_goal_invalid"),
        other => panic!("a missing goal must not become a cleared goal: {other:?}"),
    }

    let requests = goal_requests(&fake);
    assert_eq!(
        requests
            .iter()
            .filter(|entry| entry["params"]["objective"] == "missing-goal")
            .count(),
        1,
        "a rejected goal must not be retried: {requests:?}"
    );

    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Resume, None, None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    let goal = goal.expect("resumed snapshot");
    assert_eq!(goal.token_budget, Some(11_000));
    assert_eq!(goal.status, canterlot_proto::goals::GoalStatus::Active);
    fake.close().await;
}

#[tokio::test]
async fn a_non_clear_response_with_a_malformed_goal_is_rejected_without_retrying() {
    let mut fake = Fake::new(Vec::new()).with_script(GOAL_REPLAY);
    fake.start().await;
    let (outcome, goal) = goal_snapshot(
        &mut fake,
        GoalAction::Set,
        Some("neutral objective"),
        Some(11_000),
    )
    .await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal.expect("goal snapshot").token_budget, Some(11_000));

    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter
            .goal_command(GoalAction::Set, Some("malformed-goal"), None),
    )
    .await
    .expect("goal command deadline");
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Failed
    );
    let event = tokio::time::timeout(WAIT, fake.adapter.next_event())
        .await
        .expect("diagnostic deadline");
    match event {
        AdapterEvent::Diagnostic { kind, .. } => assert_eq!(kind, "codex_goal_invalid"),
        other => panic!("a malformed goal must not be applied: {other:?}"),
    }

    let requests = goal_requests(&fake);
    assert_eq!(
        requests
            .iter()
            .filter(|entry| entry["params"]["objective"] == "malformed-goal")
            .count(),
        1,
        "a malformed goal must not be retried: {requests:?}"
    );

    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Resume, None, None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal.expect("resumed snapshot").token_budget, Some(11_000));
    fake.close().await;
}

#[tokio::test]
async fn a_rejected_goal_command_keeps_the_previous_snapshot_without_retrying() {
    let mut fake = Fake::new(Vec::new()).with_script(GOAL_REPLAY);
    fake.start().await;
    let (outcome, goal) = goal_snapshot(
        &mut fake,
        GoalAction::Set,
        Some("neutral objective"),
        Some(11_000),
    )
    .await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal.expect("goal snapshot").token_budget, Some(11_000));

    let outcome = tokio::time::timeout(
        WAIT,
        fake.adapter
            .goal_command(GoalAction::Set, Some("reject-goal"), None),
    )
    .await
    .expect("goal command deadline");
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Failed
    );
    let event = tokio::time::timeout(WAIT, fake.adapter.next_event())
        .await
        .expect("diagnostic deadline");
    match event {
        AdapterEvent::Diagnostic { kind, .. } => assert_eq!(kind, "codex_goal_rejected"),
        other => panic!("a rejected goal must not change the snapshot: {other:?}"),
    }

    let requests = goal_requests(&fake);
    assert_eq!(
        requests
            .iter()
            .filter(|entry| entry["params"]["objective"] == "reject-goal")
            .count(),
        1,
        "a rejected goal must not be retried: {requests:?}"
    );

    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Resume, None, None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal.expect("resumed snapshot").token_budget, Some(11_000));
    fake.close().await;
}

#[tokio::test]
async fn goal_snapshot_shapes_are_validated_at_the_command_boundary() {
    let mut fake = Fake::new(Vec::new()).with_script(GOAL_REPLAY);
    fake.start().await;
    let (outcome, goal) = goal_snapshot(
        &mut fake,
        GoalAction::Set,
        Some("neutral objective"),
        Some(11_000),
    )
    .await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal.expect("goal snapshot").token_budget, Some(11_000));

    let cases: [(&str, Option<Option<i64>>); 8] = [
        ("bad-budget", None),
        ("zero-budget", None),
        ("wrong-thread", None),
        ("legacy-shape", Some(None)),
        ("null-thread", Some(None)),
        ("null-budget", Some(None)),
        ("omitted-budget", Some(None)),
        ("unknown-fields", Some(Some(9_000))),
    ];
    for (objective, expected) in cases {
        let outcome = tokio::time::timeout(
            WAIT,
            fake.adapter
                .goal_command(GoalAction::Set, Some(objective), None),
        )
        .await
        .expect("goal command deadline");
        let event = tokio::time::timeout(WAIT, fake.adapter.next_event())
            .await
            .expect("goal event deadline");
        match expected {
            None => {
                assert_eq!(
                    outcome,
                    canterlot_worker::adapter::GoalCommandOutcome::Failed,
                    "{objective} must be rejected"
                );
                match event {
                    AdapterEvent::Diagnostic { kind, .. } => assert_eq!(kind, "codex_goal_invalid"),
                    other => panic!("{objective} must not become a goal snapshot: {other:?}"),
                }
                let (outcome, goal) =
                    goal_snapshot(&mut fake, GoalAction::Resume, None, None).await;
                assert_eq!(
                    outcome,
                    canterlot_worker::adapter::GoalCommandOutcome::Applied
                );
                let goal = goal.expect("previous snapshot");
                assert_eq!(
                    goal.token_budget,
                    Some(11_000),
                    "{objective} must not reset the cap"
                );
                assert_eq!(goal.objective, "neutral objective");
                assert_eq!(goal.status, canterlot_proto::goals::GoalStatus::Active);
            }
            Some(budget) => {
                assert_eq!(
                    outcome,
                    canterlot_worker::adapter::GoalCommandOutcome::Applied,
                    "{objective} must be accepted"
                );
                match event {
                    AdapterEvent::Goal { goal: Some(goal) } => {
                        assert_eq!(goal.token_budget, budget, "{objective}")
                    }
                    other => panic!("{objective} must publish a goal snapshot: {other:?}"),
                }
            }
        }
        assert_eq!(
            goal_requests(&fake)
                .iter()
                .filter(|entry| entry["params"]["objective"] == objective)
                .count(),
            1,
            "{objective} must be sent once: no retry"
        );
    }
    fake.close().await;
}

#[tokio::test]
async fn clear_accepts_the_known_and_the_legacy_response_shapes() {
    let mut fake = Fake::new(Vec::new()).with_script(GOAL_REPLAY);
    fake.start().await;

    let (outcome, goal) = goal_snapshot(
        &mut fake,
        GoalAction::Set,
        Some("neutral objective"),
        Some(11_000),
    )
    .await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert!(goal.is_some());

    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Clear, None, None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal, None);

    let (outcome, goal) =
        goal_snapshot(&mut fake, GoalAction::Set, Some("neutral objective"), None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert!(goal.is_some());

    std::fs::write(fake.dir.path().join("legacy-clear"), "").unwrap();
    let (outcome, goal) = goal_snapshot(&mut fake, GoalAction::Clear, None, None).await;
    assert_eq!(
        outcome,
        canterlot_worker::adapter::GoalCommandOutcome::Applied
    );
    assert_eq!(goal, None);

    let requests = goal_requests(&fake);
    assert_eq!(requests[3]["method"], "thread/goal/clear");
    assert_eq!(requests[3]["params"]["origin"], "user");
    assert_eq!(requests[3]["params"]["threadId"], "thread-goal");
    fake.close().await;
}

#[path = "codex_catalog.rs"]
mod catalog;

fn check_codex_failure(events: &[AdapterEvent], reason: &str, summary: &str, category: &str) {
    assert!(!format!("{events:?}").contains("CANARY"));
    assert!(error_text(events).contains(reason), "{events:?}");
    let summaries: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AdapterEvent::BlockStarted { summary, .. }
            | AdapterEvent::BlockFinal { summary, .. } => summary.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(summaries, [summary, summary]);
    assert!(
        matches!(events,[..,AdapterEvent::RunFinished{error_category:Some(actual),..}] if *actual==category),
        "{events:?}"
    );
}

#[tokio::test]
async fn codex548_pending_only_matches_this_main_turn() {
    let mut lines = handshake("thread-mini");
    for (n, id) in [(10, "one"), (11, "two")] {
        lines.extend(turn_exchange(n, "thread-mini", id));
        if n == 10 {
            lines.push(note("error",json!({"threadId":"thread-mini","turnId":id,"willRetry":false,"error":{"codexErrorInfo":"responseStreamDisconnected","message":"CANARY","additionalDetails":"CANARY"}})));
        }
        for (thread, turn, retry) in [
            (Some("child"), Some(id), false),
            (Some("thread-mini"), Some("old"), false),
            (None, Some(id), false),
            (Some("thread-mini"), None, false),
            (Some("thread-mini"), Some(id), true),
        ] {
            lines.push(note("error",json!({"threadId":thread,"turnId":turn,"willRetry":retry,"error":{"codexErrorInfo":"unauthorized"}})));
        }
        lines.push(note("turn/completed",json!({"threadId":"thread-mini","turn":{"id":id,"status":"failed","error":{"codexErrorInfo":"other","message":"CANARY"},"items":[]}})));
    }
    let mut fake = Fake::new(lines);
    fake.start().await;
    let (_, first) = fake.send("hi").await;
    assert!(matches!(
        fake.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));
    let (_, second) = fake.send("again").await;
    fake.close().await;
    check_codex_failure(
        &first,
        "Соединение прервалось во время ответа Codex",
        "codex:v1:responseStreamDisconnected",
        "transport_error",
    );
    check_codex_failure(&second, "причина недоступна", "codex:v1:other", "unknown");
}

#[tokio::test]
async fn codex548_final_overrides_pending_and_filters_untrusted_fields() {
    for (info, reason, code, category) in [
        (
            json!({"responseStreamConnectionFailed":{"httpStatusCode":403,"metadata":"CANARY"}}),
            "Не удалось подключиться к потоку ответа Codex",
            "codex:v1:responseStreamConnectionFailed:403",
            "authentication_failed",
        ),
        (
            json!({"httpConnectionFailed":{"httpStatusCode":503}}),
            "HTTP 503",
            "codex:v1:httpConnectionFailed:503",
            "server_error",
        ),
        (
            json!("modelNotFound"),
            "Модель не найдена",
            "codex:v1:modelNotFound",
            "model_not_found",
        ),
        (
            json!({"CANARY":{"httpStatusCode":503}}),
            "причина недоступна",
            "codex:v1:other",
            "unknown",
        ),
        (
            json!({"responseStreamDisconnected":{"httpStatusCode":"503"}}),
            "причина недоступна",
            "codex:v1:other",
            "unknown",
        ),
        (
            json!({"responseStreamDisconnected":{"httpStatusCode":600}}),
            "причина недоступна",
            "codex:v1:other",
            "unknown",
        ),
        (
            json!({"serverOverloaded":{},"CANARY":{}}),
            "причина недоступна",
            "codex:v1:other",
            "unknown",
        ),
    ] {
        let mut lines = failed_turn(
            "thread-mini",
            "one",
            json!({"codexErrorInfo":info,"message":"CANARY model_not_found","additionalDetails":"CANARY"}),
        );
        lines.insert(lines.len()-1,note("error",json!({"threadId":"thread-mini","turnId":"one","willRetry":false,"error":{"codexErrorInfo":"serverOverloaded"}})));
        let events = run_failed_turn(lines, "hi").await;
        check_codex_failure(&events, reason, code, category);
    }
}

#[tokio::test]
async fn codex_transport_status_does_not_prove_login_or_quota() {
    for (status, category) in [
        (401, "authentication_failed"),
        (403, "authentication_failed"),
        (429, "rate_limit"),
    ] {
        let events = run_failed_turn(
            failed_turn(
                "thread-mini",
                "one",
                json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":status}}}),
            ),
            "hi",
        )
        .await;
        check_codex_failure(
            &events,
            &format!("HTTP {status}"),
            &format!("codex:v1:httpConnectionFailed:{status}"),
            category,
        );
        assert!(!events.iter().any(|e| matches!(
            e,
            AdapterEvent::Limit(_)
                | AdapterEvent::Diagnostic {
                    kind: "auth_required",
                    ..
                }
        )));
    }
}
