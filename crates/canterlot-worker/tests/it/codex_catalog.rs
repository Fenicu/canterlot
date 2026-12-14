//! Живой каталог навыков Codex: только просмотр через текущий app-server.
//! Фейк — отдельный скрипт с состоянием на файлах рядом с собой: версия CLI,
//! форма результата треда, задержка и форма ответа `skills/list` задают тесты.

use super::*;
use canterlot_proto::worker::v1::{
    RequestSessionCatalog, SessionCatalogEntryKind, SessionCatalogReply, SessionCatalogStatus,
};
use canterlot_worker::adapter::{SessionCatalogHandle, codex::CodexAdapter};

type MutateCatalog = Box<dyn Fn(&mut RequestSessionCatalog)>;

const CATALOG_FAKE: &str = r##"#!/usr/bin/env python3
import json, sys, pathlib, time
d = pathlib.Path(__file__).parent
if '--version' in sys.argv:
    vf = d/'version'
    print(vf.read_text().strip() if vf.exists() else 'codex-cli 0.177.4')
    sys.exit(0)
log = (d/'stdin.log').open('a')
def emit(obj):
    print(json.dumps(obj), flush=True)
def sandbox_obj(mode):
    return {'read-only': {'type':'readOnly','networkAccess':False},
            'danger-full-access': {'type':'dangerFullAccess'},
            'workspace-write': {'type':'workspaceWrite'}}.get(mode, {'type':'readOnly','networkAccess':False})
def thread_result(p, tid):
    vf = d/'thread-version'
    ver = vf.read_text().strip() if vf.exists() else '0.177.4'
    mode_file = d/'thread-cwd-mode'
    mode = mode_file.read_text().strip() if mode_file.exists() else 'echo'
    thread = {'id': tid, 'model': p.get('model') or 'gpt-6-luna', 'cliVersion': ver}
    result = {
        'approvalPolicy': p.get('approvalPolicy') or 'on-request',
        'model': p.get('model') or 'gpt-6-luna',
        'sandbox': sandbox_obj(p.get('sandbox')),
        'instructionSources': [],
        'thread': thread,
    }
    if mode == 'echo':
        cwd = p.get('cwd')
        if cwd:
            result['cwd'] = cwd
            thread['cwd'] = cwd
    elif mode == 'fixed':
        fixed = (d/'thread-cwd-value').read_text().strip()
        result['cwd'] = fixed
        thread['cwd'] = fixed
    return result
for raw in sys.stdin:
    log.write(raw); log.flush()
    try: msg = json.loads(raw)
    except json.JSONDecodeError: continue
    method = msg.get('method')
    if not isinstance(method, str): continue
    rid = msg.get('id')
    p = msg.get('params') if isinstance(msg.get('params'), dict) else {}
    if method == 'skills/list':
        (d/'skills-params.json').write_text(json.dumps(p))
        if (d/'skills-changed-before').exists():
            (d/'skills-changed-before').unlink()
            emit({'method':'skills/changed','params':{}})
        if (d/'skills-collision').exists():
            emit({'id': rid, 'method': 'item/commandExecution/requestApproval',
                  'params': {'threadId': 'thread-1', 'turnId': 'turn-x', 'itemId': 'exec-1',
                             'command': 'synthetic', 'cwd': '/synthetic'}})
        delay = d/'skills-delay-ms'
        if delay.exists():
            time.sleep(int(delay.read_text().strip() or 0)/1000)
        if (d/'skills-exit').exists():
            sys.exit(0)
        if (d/'skills-error').exists():
            if rid is not None:
                emit({'id': rid, 'error': {'code': -32000, 'message': 'synthetic failure text'}})
            continue
        raw_file = d/'skills-raw'
        if raw_file.exists():
            print(raw_file.read_text().strip(), flush=True)
            continue
        template = (d/'skills-reply.json').read_text()
        cwd = (p.get('cwds') or [''])[0]
        result = json.loads(template.replace('__CWD__', cwd))
        if rid is not None: emit({'id': rid, 'result': result})
        if (d/'skills-changed-after').exists():
            (d/'skills-changed-after').unlink()
            emit({'method':'skills/changed','params':{}})
        continue
    if method == 'initialize': result = {'codexHome': str(d/'home')}
    elif method == 'account/read': result = {'account': {'type': 'chatgpt'}, 'requiresOpenaiAuth': True}
    elif method == 'config/read': result = {'config': {}, 'origins': {}, 'layers': []}
    elif method == 'model/list': result = {'data': []}
    elif method == 'thread/start': result = thread_result(p, 'thread-1')
    elif method == 'thread/resume': result = thread_result(p, p.get('threadId') or 'thread-1')
    elif method == 'thread/fork': result = thread_result(p, 'thread-fork')
    elif method == 'turn/start':
        result = {'turn': {'id': 'turn-1', 'status': 'inProgress'}}
        if rid is not None: emit({'id': rid, 'result': result})
        if not (d/'turn-hold').exists():
            client = p.get('clientUserMessageId')
            item = {'id': 'u-1', 'type': 'userMessage', 'clientId': client, 'content': []}
            emit({'method':'item/started','params':{'threadId': p.get('threadId'),'turnId':'turn-1','item': item}})
            emit({'method':'item/completed','params':{'threadId': p.get('threadId'),'turnId':'turn-1','completedAtMs':1,'item': item}})
            emit({'method':'turn/completed','params':{'threadId': p.get('threadId'),'turn':{'id':'turn-1','status':'completed'}}})
        continue
    else: result = {}
    if rid is not None: emit({'id': rid, 'result': result})
"##;

struct CatFake {
    dir: TempDir,
    group: TreeContainment,
    adapter: CodexAdapter,
    spec: StartSpec,
}

impl CatFake {
    fn build(deadline: Duration, catalog_timeout: Duration) -> Self {
        let dir = TempDir::new().unwrap();
        let exe = dir.path().join("fake-codex");
        fake_exec::write_executable(&exe, CATALOG_FAKE, 0o700);
        let codex = CodexConfig {
            executable: exe,
            ..Default::default()
        };
        let adapter = CodexAdapter::new(codex, dir.path().join("exec"), deadline)
            .with_catalog_timeout(catalog_timeout);
        let spec = StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 3,
            workdir: dir.path().canonicalize().unwrap(),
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

    fn new() -> Self {
        Self::build(Duration::from_secs(5), Duration::from_secs(5))
    }

    fn write_file(&self, name: &str, content: &str) {
        std::fs::write(self.dir.path().join(name), content).unwrap();
    }

    fn write_skill(&self, cwd: &Path, name: &str) {
        let skill_dir = cwd.join(".agents/skills").join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), b"synthetic skill\n").unwrap();
    }

    fn reply_with(&self, skills: Vec<Value>) {
        let reply = json!({"data": [{"cwd": "__CWD__", "skills": skills, "errors": []}]});
        self.write_file("skills-reply.json", &reply.to_string());
    }

    async fn start(&mut self) -> String {
        tokio::time::timeout(WAIT, self.adapter.start(&self.spec, &self.group))
            .await
            .unwrap()
            .unwrap()
            .native_conversation_id
    }

    fn catalog_request(&self) -> RequestSessionCatalog {
        RequestSessionCatalog {
            request_id: Uuid::now_v7().to_string(),
            conversation_id: Uuid::now_v7().to_string(),
            execution_id: self.spec.execution_id.to_string(),
            execution_generation: self.spec.generation,
            harness: "codex".into(),
        }
    }

    async fn drive(&mut self, handle: &mut SessionCatalogHandle) -> SessionCatalogReply {
        for _ in 0..600 {
            if let Some(reply) = handle.try_take() {
                return reply;
            }
            match tokio::time::timeout(Duration::from_millis(25), self.adapter.next_event()).await {
                Ok(AdapterEvent::ProcessExited { .. }) => {
                    panic!("adapter process exited while waiting for the catalog")
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        panic!("catalog handle never answered");
    }

    async fn pump_briefly(&mut self) {
        for _ in 0..40 {
            if tokio::time::timeout(Duration::from_millis(25), self.adapter.next_event())
                .await
                .is_err()
            {
                // Пустой ход насоса: ждали именно качания, не события.
            }
        }
    }

    fn stdin_requests(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("stdin.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|value| value.get("method").is_some())
            .collect()
    }

    fn skills_requests(&self) -> Vec<Value> {
        self.stdin_requests()
            .into_iter()
            .filter(|value| value["method"] == "skills/list")
            .collect()
    }

    async fn close(&mut self) {
        tokio::time::timeout(WAIT, self.adapter.close(CloseMode::Graceful, &self.group))
            .await
            .unwrap()
            .unwrap();
    }
}

fn repo_skill(name: &str, scope_extra: Value) -> Value {
    let mut row = json!({
        "name": name,
        "description": "synthetic skill description",
        "path": format!("__CWD__/.agents/skills/{name}/SKILL.md"),
        "scope": "repo",
        "enabled": true,
        "pluginId": null,
    });
    row.as_object_mut()
        .unwrap()
        .extend(scope_extra.as_object().unwrap().clone());
    row
}

fn status(reply: &SessionCatalogReply) -> i32 {
    reply.status
}

fn assert_refusal(reply: &SessionCatalogReply, request: &RequestSessionCatalog, expected: i32) {
    assert_eq!(status(reply), expected);
    assert_eq!(reply.request.as_ref(), Some(request));
    assert!(reply.snapshot_id.is_empty());
    assert!(reply.entries.is_empty());
}

#[tokio::test]
async fn catalog_ready_projects_real_shapes_and_sends_one_exact_request() {
    let mut fake = CatFake::new();
    for name in ["review", "deploy-notes", "plain-interface"] {
        fake.write_skill(fake.dir.path(), name);
    }
    let mut dependent = repo_skill("needs-dep", json!({}));
    dependent["dependencies"] = json!({"tools": [
        {"type": "mcp", "value": "example-local", "description": "synthetic local dependency",
         "transport": "stdio", "command": "example-command", "url": "http://127.0.0.1:9/synthetic"},
        {"type": "mcp", "value": "example-two"},
    ]});
    let bundled = json!({
        "name": "bundled-sys",
        "description": "synthetic bundled skill",
        "path": "/synthetic/codex/skills/bundled-sys/SKILL.md",
        "scope": "system",
        "enabled": true,
        "pluginId": null,
        "interface": {"displayName": "Bundled", "shortDescription": "synthetic"},
        "shortDescription": "synthetic",
    });
    let user_same = json!({
        "name": "review",
        "description": "synthetic user skill",
        "path": "/synthetic/codex-home/skills/review/SKILL.md",
        "scope": "user",
        "enabled": true,
        "pluginId": null,
    });
    let mut plugin = repo_skill("plug", json!({}));
    plugin["pluginId"] = json!("example@example");
    let mut disabled = repo_skill("off", json!({}));
    disabled["enabled"] = json!(false);
    let interface_row = repo_skill(
        "plain-interface",
        json!({"interface": {"displayName": "Plain"}}),
    );
    fake.reply_with(vec![
        bundled,
        repo_skill("review", json!({})),
        user_same,
        repo_skill("deploy-notes", json!({})),
        disabled,
        plugin,
        dependent,
        interface_row,
    ]);
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;

    assert_eq!(reply.request.as_ref(), Some(&request));
    assert_eq!(status(&reply), SessionCatalogStatus::Ready as i32);
    let snapshot = Uuid::parse_str(&reply.snapshot_id).unwrap();
    assert_eq!(snapshot.to_string(), reply.snapshot_id);
    assert_ne!(snapshot, Uuid::nil());
    let names: Vec<&str> = reply
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["review", "deploy-notes", "plain-interface"]);
    let mut selections = std::collections::HashSet::new();
    for entry in &reply.entries {
        let selection = Uuid::parse_str(&entry.selection_id).unwrap();
        assert_eq!(selection.to_string(), entry.selection_id);
        assert!(selections.insert(entry.selection_id.clone()));
        assert_eq!(
            entry.kind,
            SessionCatalogEntryKind::CodexProjectSkill as i32
        );
        assert_eq!(
            fake.adapter.session_catalog_selection(&entry.selection_id),
            Some(entry.name.clone())
        );
    }
    assert_eq!(fake.adapter.session_catalog_selection("bogus"), None);

    let sent = fake.skills_requests();
    assert_eq!(sent.len(), 1);
    let canonical = fake.dir.path().canonicalize().unwrap();
    assert_eq!(
        sent[0]["params"],
        json!({"cwds": [canonical.to_string_lossy()], "forceReload": true})
    );
    fake.close().await;
}

#[tokio::test]
async fn catalog_ready_empty_when_only_system_rows() {
    let mut fake = CatFake::new();
    fake.reply_with(vec![json!({
        "name": "bundled-sys",
        "description": "synthetic bundled skill",
        "path": "/synthetic/codex/skills/bundled-sys/SKILL.md",
        "scope": "system",
        "enabled": true,
        "pluginId": null,
    })]);
    fake.start().await;
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;
    assert_eq!(reply.request.as_ref(), Some(&request));
    assert_eq!(status(&reply), SessionCatalogStatus::Ready as i32);
    assert!(Uuid::parse_str(&reply.snapshot_id).is_ok());
    assert!(reply.entries.is_empty());
    fake.close().await;
}

#[tokio::test]
async fn catalog_unavailable_when_probe_version_is_not_0_177_4() {
    let mut fake = CatFake::new();
    fake.write_file("version", "codex-cli 0.177.3\n");
    fake.reply_with(vec![]);
    fake.start().await;
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(fake.skills_requests().is_empty());
    fake.close().await;
}

#[tokio::test]
async fn catalog_unavailable_when_thread_version_differs_from_probe() {
    let mut fake = CatFake::new();
    fake.write_file("thread-version", "0.177.3");
    fake.reply_with(vec![]);
    fake.start().await;
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(fake.skills_requests().is_empty());
    fake.close().await;
}

#[tokio::test]
async fn catalog_unavailable_when_thread_result_has_no_cwd() {
    let mut fake = CatFake::new();
    fake.write_file("thread-cwd-mode", "absent");
    fake.reply_with(vec![]);
    fake.start().await;
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(
        fake.skills_requests().is_empty(),
        "spec workdir must not be assumed"
    );
    fake.close().await;
}

#[tokio::test]
async fn catalog_rejects_thread_cwd_from_another_project_without_any_request() {
    let mut fake = CatFake::new();
    let other = TempDir::new().unwrap();
    fake.write_skill(other.path(), "elsewhere-skill");
    let other_canonical = other.path().canonicalize().unwrap();
    fake.write_file("thread-cwd-mode", "fixed");
    fake.write_file("thread-cwd-value", &other_canonical.to_string_lossy());
    fake.reply_with(vec![repo_skill("elsewhere-skill", json!({}))]);
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(
        fake.skills_requests().is_empty(),
        "another project's directory must never be probed"
    );
    fake.close().await;

    // Псевдоним доверенного каталога (`/.`) — тот же отказ без запроса:
    // сырая строка обязана совпасть с каноническим доверенным точно.
    let mut aliased = CatFake::new();
    let aliased_value = format!(
        "{}/.",
        aliased.dir.path().canonicalize().unwrap().to_string_lossy()
    );
    aliased.write_file("thread-cwd-mode", "fixed");
    aliased.write_file("thread-cwd-value", &aliased_value);
    aliased.reply_with(vec![]);
    aliased.start().await;
    let request = aliased.catalog_request();
    let mut handle = aliased.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(aliased.skills_requests().is_empty());
    aliased.close().await;
}

#[tokio::test]
async fn catalog_identity_mismatches_are_unavailable_without_any_request() {
    let mut fake = CatFake::new();
    fake.reply_with(vec![]);
    fake.start().await;
    let base = fake.catalog_request();
    let mut mutations: Vec<MutateCatalog> = vec![
        Box::new(|request| request.harness = "pi".into()),
        Box::new(|request| request.execution_id = Uuid::now_v7().to_string()),
        Box::new(|request| request.execution_generation += 1),
        Box::new(|request| request.execution_generation = 0),
        Box::new(|request| request.execution_id = "not-a-uuid".into()),
        Box::new(|request| request.conversation_id = String::new()),
        Box::new(|request| request.request_id = String::new()),
    ];
    for mutate in mutations.drain(..) {
        let mut request = base.clone();
        mutate(&mut request);
        let mut handle = fake.adapter.request_session_catalog(request.clone());
        let reply = handle.try_take().expect("immediate refusal");
        assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    }
    assert!(fake.skills_requests().is_empty());
    fake.close().await;
}

#[tokio::test]
async fn catalog_before_start_is_unavailable() {
    let mut fake = CatFake::new();
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
}

#[tokio::test]
async fn catalog_busy_during_a_live_turn() {
    let mut fake = CatFake::build(Duration::from_millis(700), Duration::from_secs(5));
    fake.write_file("turn-hold", "");
    fake.start().await;
    let turn = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "hold".into(),
        files: vec![],
        settings: None,
    };
    let outcome = tokio::time::timeout(WAIT, fake.adapter.transmit(&turn, &fake.group))
        .await
        .unwrap();
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate busy");
    assert_refusal(&reply, &request, SessionCatalogStatus::Busy as i32);
    assert!(fake.skills_requests().is_empty());
    fake.close().await;
}

#[tokio::test]
async fn catalog_repeated_call_while_pending_is_busy_and_first_completes() {
    let mut fake = CatFake::new();
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.write_file("skills-delay-ms", "900");
    fake.start().await;

    let first_request = fake.catalog_request();
    let mut first = fake.adapter.request_session_catalog(first_request.clone());
    let second_request = fake.catalog_request();
    let mut second = fake.adapter.request_session_catalog(second_request.clone());
    let second_reply = second.try_take().expect("immediate busy");
    assert_refusal(
        &second_reply,
        &second_request,
        SessionCatalogStatus::Busy as i32,
    );

    let reply = fake.drive(&mut first).await;
    assert_eq!(reply.request.as_ref(), Some(&first_request));
    assert_eq!(status(&reply), SessionCatalogStatus::Ready as i32);
    assert_eq!(fake.skills_requests().len(), 1);
    fake.close().await;
}

#[tokio::test]
async fn catalog_skills_changed_aborts_pending_and_late_reply_is_ignored() {
    let mut fake = CatFake::new();
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.write_file("skills-delay-ms", "300");
    fake.write_file("skills-changed-before", "");
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;
    assert_refusal(&reply, &request, SessionCatalogStatus::Busy as i32);

    std::fs::remove_file(fake.dir.path().join("skills-delay-ms")).unwrap();
    let second_request = fake.catalog_request();
    let mut second = fake.adapter.request_session_catalog(second_request.clone());
    let second_reply = fake.drive(&mut second).await;
    assert_eq!(status(&second_reply), SessionCatalogStatus::Ready as i32);
    assert_eq!(fake.skills_requests().len(), 2);
    fake.close().await;
}

#[tokio::test]
async fn catalog_dropped_handle_cancels_pending_and_next_call_works() {
    let mut fake = CatFake::new();
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.write_file("skills-delay-ms", "300");
    fake.start().await;

    let handle = fake.adapter.request_session_catalog(fake.catalog_request());
    drop(handle);
    fake.pump_briefly().await;

    std::fs::remove_file(fake.dir.path().join("skills-delay-ms")).unwrap();
    let request = fake.catalog_request();
    let mut second = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut second).await;
    assert_eq!(reply.request.as_ref(), Some(&request));
    assert_eq!(status(&reply), SessionCatalogStatus::Ready as i32);
    fake.close().await;
}

#[tokio::test]
async fn catalog_timeout_is_busy_and_late_reply_does_not_poison_next_call() {
    let mut fake = CatFake::build(Duration::from_secs(5), Duration::from_millis(300));
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.write_file("skills-delay-ms", "900");
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;
    assert_refusal(&reply, &request, SessionCatalogStatus::Busy as i32);

    std::fs::remove_file(fake.dir.path().join("skills-delay-ms")).unwrap();
    // Поздний ответ первого запроса ещё спит в последовательном двойнике:
    // даём ему прийти и уйти в никуда до второго запроса.
    for _ in 0..60 {
        let _ = tokio::time::timeout(Duration::from_millis(25), fake.adapter.next_event()).await;
    }
    let second_request = fake.catalog_request();
    let mut second = fake.adapter.request_session_catalog(second_request.clone());
    let second_reply = fake.drive(&mut second).await;
    assert_eq!(second_reply.request.as_ref(), Some(&second_request));
    assert_eq!(status(&second_reply), SessionCatalogStatus::Ready as i32);
    fake.close().await;
}

#[tokio::test]
async fn catalog_rpc_error_is_unavailable_without_leaking_its_text() {
    let mut fake = CatFake::new();
    fake.write_file("skills-error", "");
    fake.start().await;
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(!format!("{reply:?}").contains("synthetic failure text"));
    fake.close().await;
}

#[tokio::test]
async fn catalog_malformed_reply_is_unavailable() {
    let mut fake = CatFake::new();
    fake.write_file("skills-reply.json", r#"{"data": {}}"#);
    fake.start().await;
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    fake.close().await;
}

#[tokio::test]
async fn catalog_fork_execution_is_unavailable_without_any_request() {
    let mut fake = CatFake::new();
    fake.spec.fork = Some(ForkSpec {
        parent_native_id: "parent-thread".into(),
        side_mcp: true,
        cut: None,
    });
    fake.reply_with(vec![]);
    let native = fake.start().await;
    assert_eq!(native, "thread-fork");
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(fake.skills_requests().is_empty());
    fake.close().await;
}

#[tokio::test]
async fn catalog_pending_does_not_block_interrupt_or_close() {
    let mut fake = CatFake::new();
    fake.write_file("skills-delay-ms", "900");
    fake.reply_with(vec![]);
    fake.start().await;
    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());

    let outcome = tokio::time::timeout(Duration::from_secs(2), fake.adapter.interrupt())
        .await
        .expect("interrupt blocked behind the catalog");
    assert!(matches!(
        outcome,
        canterlot_worker::adapter::InterruptOutcome::NotApplicable
    ));

    fake.close().await;
    assert!(handle.is_finished());
    let reply = handle
        .try_take()
        .expect("close aborted the pending catalog");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
}

#[tokio::test]
async fn catalog_unused_sends_no_skills_list_and_normal_turn_still_works() {
    let mut fake = CatFake::new();
    fake.start().await;
    let turn = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "say it".into(),
        files: vec![],
        settings: None,
    };
    let command_id = turn.command_id;
    let outcome = tokio::time::timeout(WAIT, fake.adapter.transmit(&turn, &fake.group))
        .await
        .unwrap();
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "{outcome:?}"
    );
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_millis(25), fake.adapter.next_event()).await {
            Ok(AdapterEvent::RunFinished {
                input_command_id, ..
            }) if input_command_id == command_id => {
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(fake.skills_requests().is_empty());
    fake.close().await;
}

#[test]
fn default_catalog_hook_of_other_harnesses_is_inert() {
    let dir = TempDir::new().unwrap();
    let context = AdapterContext {
        transmit_deadline: WAIT,
        ready_deadline: WAIT,
        exec_dir: dir.path().into(),
        claude_code: Some(canterlot_worker::config::ClaudeCodeConfig::default()),
        codex: None,
        opencode: None,
        pi: None,
        delegate_mcp_servers: Vec::new(),
    };
    let mut adapter = adapter::registry_with("claude_code", &context).expect("claude registered");
    let request = RequestSessionCatalog {
        request_id: Uuid::now_v7().to_string(),
        conversation_id: Uuid::now_v7().to_string(),
        execution_id: Uuid::now_v7().to_string(),
        execution_generation: 1,
        harness: "claude_code".into(),
    };
    let mut handle = adapter.request_session_catalog(request.clone());
    assert!(handle.is_finished());
    let reply = handle.try_take().expect("immediate refusal");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    assert!(handle.try_take().is_none());
}

#[tokio::test]
async fn catalog_dropped_before_first_pump_sends_nothing() {
    let mut fake = CatFake::new();
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.start().await;

    let handle = fake.adapter.request_session_catalog(fake.catalog_request());
    drop(handle);
    fake.pump_briefly().await;
    assert!(
        fake.skills_requests().is_empty(),
        "cancelled before the first pump: the query must never be written"
    );

    let request = fake.catalog_request();
    let mut second = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut second).await;
    assert_eq!(reply.request.as_ref(), Some(&request));
    assert_eq!(status(&reply), SessionCatalogStatus::Ready as i32);
    assert_eq!(fake.skills_requests().len(), 1);
    fake.close().await;
}

#[tokio::test]
async fn catalog_transmit_invalidates_pending_query_before_sending_it() {
    let mut fake = CatFake::new();
    fake.reply_with(vec![]);
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let turn = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "say it".into(),
        files: vec![],
        settings: None,
    };
    let outcome = tokio::time::timeout(WAIT, fake.adapter.transmit(&turn, &fake.group))
        .await
        .unwrap();
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "{outcome:?}"
    );
    let reply = handle
        .try_take()
        .expect("transmit aborted the pending catalog");
    assert_refusal(&reply, &request, SessionCatalogStatus::Busy as i32);
    assert!(fake.skills_requests().is_empty());
    fake.close().await;
}

#[tokio::test]
async fn catalog_ready_prefetched_then_revoked_by_compaction_is_busy() {
    let mut fake = CatFake::new();
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    for _ in 0..600 {
        if handle.is_finished() {
            break;
        }
        let _ = tokio::time::timeout(Duration::from_millis(25), fake.adapter.next_event()).await;
    }
    assert!(handle.is_finished(), "ready reply was prefetched");

    let outcome = tokio::time::timeout(WAIT, fake.adapter.compact(Uuid::now_v7()))
        .await
        .expect("compaction blocked");
    assert!(matches!(
        outcome,
        canterlot_worker::adapter::CompactOutcome::Accepted
    ));
    let reply = handle.try_take().expect("revoked reply");
    assert_refusal(&reply, &request, SessionCatalogStatus::Busy as i32);
    assert_eq!(fake.adapter.session_catalog_selection("anything"), None);
    fake.close().await;
}

#[tokio::test]
async fn catalog_changed_after_reply_revokes_the_ready_snapshot() {
    let mut fake = CatFake::new();
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.write_file("skills-changed-after", "");
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;
    assert_refusal(&reply, &request, SessionCatalogStatus::Busy as i32);
    assert_eq!(fake.adapter.session_catalog_selection("anything"), None);
    fake.close().await;
}

#[tokio::test]
async fn catalog_eof_aborts_pending_as_unavailable() {
    let mut fake = CatFake::new();
    fake.write_file("skills-exit", "");
    fake.reply_with(vec![]);
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let mut reply = None;
    for _ in 0..600 {
        if let Some(answer) = handle.try_take() {
            reply = Some(answer);
            break;
        }
        let _ = tokio::time::timeout(Duration::from_millis(25), fake.adapter.next_event()).await;
    }
    let reply = reply.expect("EOF aborted the pending catalog");
    assert_refusal(&reply, &request, SessionCatalogStatus::Unavailable as i32);
    fake.close().await;
}

#[tokio::test]
async fn catalog_server_request_on_same_numeric_id_does_not_take_the_query() {
    let mut fake = CatFake::new();
    fake.write_skill(fake.dir.path(), "review");
    fake.reply_with(vec![repo_skill("review", json!({}))]);
    fake.write_file("skills-collision", "");
    fake.start().await;

    let request = fake.catalog_request();
    let mut handle = fake.adapter.request_session_catalog(request.clone());
    let reply = fake.drive(&mut handle).await;
    assert_eq!(reply.request.as_ref(), Some(&request));
    assert_eq!(status(&reply), SessionCatalogStatus::Ready as i32);
    let names: Vec<&str> = reply
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["review"]);
    assert_eq!(fake.skills_requests().len(), 1);
    fake.close().await;
}
