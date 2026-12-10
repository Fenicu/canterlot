#!/usr/bin/python3
import json, os, sys, pathlib, signal, select, time, subprocess, hashlib, fcntl
d=pathlib.Path(__file__).parent
if '--version' in sys.argv:
    count=d/'version-count'
    try: n=int(count.read_text())
    except Exception: n=0
    count.write_text(str(n+1))
    delay=d/'version-delay'
    if delay.exists():
        wait=float(delay.read_text())/1000
        delay.unlink()
        time.sleep(wait)
    v=(d/'version').read_text() if (d/'version').exists() else '2.1.311'
    print(v); sys.exit(1 if v=='failed' else 0)
# Тест узкого pipe: двойник сам сужает свой stdout, чтобы поток кадров не влезал
# в буфер и читатель был обязан их забирать. Это свойство одного pipe, не системы.
if (d/'pipe-bytes').exists(): fcntl.fcntl(1, fcntl.F_SETPIPE_SZ, int((d/'pipe-bytes').read_text()))
(d/'args.json').write_text(json.dumps(sys.argv[1:]))
(d/'connectors.json').write_text(json.dumps(os.environ.get('ENABLE_CLAUDEAI_MCP_SERVERS')))
# Двойник может требовать записанную беседу для `--resume`: так ведёт себя CLI, пока
# ребёнок нативной ветки не получил первый ввод (проба q4b). Запрос без форка к
# несохранённому id — отказ, а не тихий запуск.
if (d/'resume-guard').exists() and '--resume' in sys.argv and '--fork-session' not in sys.argv:
    rid=sys.argv[sys.argv.index('--resume')+1]
    if rid.startswith('/'):
        saved=pathlib.Path(rid).is_file()
    else:
        cfg=pathlib.Path(os.environ.get('CLAUDE_CONFIG_DIR') or (pathlib.Path.home()/'.claude'))
        saved=bool([p for p in (cfg/'projects').glob('*/'+rid+'.jsonl') if p.is_file()])
    if not saved:
        (d/'resume-guard-refused').write_text('1')
        sys.exit(2)
# Нативная ветка: разыграть историю источника до разреза. CLI ищет запись по машине,
# но воркер передаёт абсолютный путь; id оставлен запасным путём для проб.
def sha(p): return hashlib.sha256(p.read_bytes()).hexdigest()
def replay_branch():
    if not ('--fork-session' in sys.argv and '--resume-session-at' in sys.argv and '--resume' in sys.argv): return
    parent=sys.argv[sys.argv.index('--resume')+1]
    cut=sys.argv[sys.argv.index('--resume-session-at')+1]
    path=pathlib.Path(parent)
    if not path.is_absolute():
        config=pathlib.Path(os.environ.get('CLAUDE_CONFIG_DIR') or (pathlib.Path.home()/'.claude'))
        found=[p for p in (config/'projects').glob('*/'+parent+'.jsonl') if p.is_file()]
        if len(found)!=1:
            (d/'branch-source-missing').write_text('1'); return
        path=found[0]
    if not path.is_file():
        (d/'branch-source-missing').write_text('1'); return
    before=sha(path)
    kept=[]; found=False
    for line in path.read_text().splitlines():
        kept.append(line)
        try: rec=json.loads(line)
        except Exception: continue
        if rec.get('uuid')==cut:
            found=True; break
    (d/'branch-history.jsonl').write_text('\n'.join(kept)+'\n')
    (d/'branch-cut-found').write_text('1' if found else '0')
    (d/'source-hash-before').write_text(before)
    (d/'source-hash-after').write_text(sha(path))
    (d/'branch-cwd').write_text(os.getcwd())
replay_branch()

# Форк 2.1.325 отдаёт заказанный --session-id, а не id родителя из --resume.
if '--fork-session' in sys.argv and '--session-id' in sys.argv:
    sid=sys.argv[sys.argv.index('--session-id')+1]
else:
    sid=sys.argv[sys.argv.index('--resume')+1] if '--resume' in sys.argv else sys.argv[sys.argv.index('--session-id')+1]
def emit(v):
    if isinstance(v,str): print(v,flush=True); return
    if v.get('subtype')=='init': v=dict(v,session_id=sid)
    print(json.dumps(v),flush=True)
def interrupted(*_):
    # CLI пережил сигнал и ход не остановил: исход прерывания остаётся неопределённым.
    if (d/'sigint-ignored').exists(): return
    for v in json.loads((d/'interrupt.json').read_text()): emit(v)
    sys.exit(0)
signal.signal(signal.SIGINT,interrupted)
relay=None
for n,line in enumerate(sys.stdin,1):
    with (d/'stdin.log').open('a') as f: f.write(line)
    if n==1:
        (d/'first-turn-cwd').write_text(os.getcwd())
    v=json.loads(line)
    if v.get('type')=='control_request':
        emit({'type':'control_response','response':{'subtype':'success','request_id':v['request_id'],'response':{}}}); continue
    # Файлы хода читаются до init: после init тесту остаётся только срок передачи, а на
    # занятом диске открыть файл можно и за секунды.
    delay=int((d/'init-delay').read_text())/1000 if (d/'init-delay').exists() else 0
    init_mode=(d/'init-mode').read_text() if (d/'init-mode').exists() else 'before'
    frames=json.loads((d/('turn'+str(n)+'.json')).read_text())
    if delay: time.sleep(delay)
    init={'type':'system','subtype':'init','session_id':sid,'model':'claude-haiku-test','permissionMode':'default','mcp_servers':[{'name':'canterlot','status':'connected'}]}
    if init_mode=='before': emit(init)
    for frame in frames:
        if frame=='@probe':
            if select.select([sys.stdin],[],[],0.2)[0]: (d/'early').write_text('early input')
        elif isinstance(frame,str) and frame.startswith('@request:'):
            if relay is None:
                mcp_config=pathlib.Path(sys.argv[sys.argv.index('--mcp-config')+1])
                exec_dir=mcp_config.parent
                server_env=json.loads(mcp_config.read_text())['mcpServers']['canterlot'].get('env',{})
                relay=subprocess.Popen([(d/'relay-exe').read_text(),'mcp-relay','--socket',str(exec_dir/'mcp.sock')],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True,env={**os.environ,**server_env})
            call=json.loads((d/'mcp-calls.json').read_text())[int(frame.split(':')[1])]
            relay.stdin.write(json.dumps(call)+'\n'); relay.stdin.flush()
            if not select.select([relay.stdout],[],[],30)[0]: raise RuntimeError('MCP reply timeout')
            with (d/'mcp-replies.jsonl').open('a') as replies: replies.write(relay.stdout.readline())
        elif frame=='@wait':
            (d/'waiting').write_text('1')
            while True: time.sleep(1)
        elif frame=='@control':
            # Дождаться запроса прерывания посреди хода и ответить квитанцией: цикл
            # выше прочёл бы его только после всех кадров этого ввода.
            line=sys.stdin.readline()
            with (d/'stdin.log').open('a') as f: f.write(line)
            control=json.loads(line)
            emit({'type':'control_response','response':{'subtype':'success','request_id':control['request_id'],'response':{'still_queued':[]}}})
        elif frame=='@stdin':
            # Ждать следующей строки stdin, не читая её: кадр вливания уже записан.
            select.select([sys.stdin],[],[])
        elif frame=='@eof':
            # Ждать закрытия stdin: остальные кадры хода уходят уже во время мягкой остановки.
            while sys.stdin.readline(): pass
        elif isinstance(frame,str) and frame.startswith('@sleep:'): time.sleep(int(frame.split(':')[1])/1000)
        elif frame=='@exit': sys.exit(7)
        else:
            # "@input" в user_message_uuids и command_uuid заменяется UUID присланного ввода.
            if isinstance(frame,dict):
                if frame.get('user_message_uuids')==['@input']: frame=dict(frame,user_message_uuids=[v['uuid']])
                if frame.get('command_uuid')=='@input': frame=dict(frame,command_uuid=v['uuid'])
            emit(frame)
    if init_mode=='after': emit(init)
if relay is not None:
    relay.stdin.close(); relay.wait(timeout=10)
