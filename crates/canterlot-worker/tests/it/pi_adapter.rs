#![forbid(unsafe_code)]

//! Адаптер Pi на двойнике `fake-pi` (L1): настоящий процесс, RPC по stdin/stdout
//! и записанные кадры этапа 0. Сценарии герметичны: каталог агента и сессии во
//! временном каталоге, провайдер не нужен.

use canterlot_proto::requests::{AnswerValue, DecisionPayload, PermissionBehavior};
use canterlot_proto::worker::v1::{
    RequestSessionCatalog, SessionCatalogEntryKind, SessionCatalogStatus,
};
use canterlot_worker::adapter::canterlot_mcp::relay_hello;
use canterlot_worker::{
    adapter::{
        Adapter, AdapterError, AdapterEvent, AgentCallResult, BlockKind, CloseMode, CompactOutcome,
        DecisionOutcome, InstructionMode, InstructionSpec, InterruptOutcome, LimitFact,
        LimitWindow, Phase, RunEnd, SettingsChange, StartSpec, Started, SteerOutcome, TodoStatus,
        Transmission, TransmitOutcome,
        pi::{PiAdapter, events::evidence_path},
    },
    config::PiConfig,
    containment::TreeContainment,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);

fn instructions() -> InstructionSpec {
    InstructionSpec {
        mode: InstructionMode::Clean,
        text: String::new(),
        preset_id: None,
        revision: 0,
        title: String::new(),
    }
}

fn preset(text: &str) -> InstructionSpec {
    InstructionSpec {
        mode: InstructionMode::Preset,
        text: text.into(),
        preset_id: Some(Uuid::nil()),
        revision: 1,
        title: "Пресет".into(),
    }
}

struct Bench {
    _root: TempDir,
    data: PathBuf,
    exec: PathBuf,
    home: PathBuf,
    cfg: PiConfig,
    adapter: PiAdapter,
    group: TreeContainment,
    spec: StartSpec,
    log: PathBuf,
}

impl Bench {
    fn new(script: &Path, flags: &[&str]) -> Self {
        let root = TempDir::new().unwrap();
        Self::with_root(root, script, flags)
    }

    /// Сценарий, собранный тестом: двойник читает его как записанную фикстуру.
    fn scripted(script: &str, flags: &[&str]) -> Self {
        let root = TempDir::new().unwrap();
        let path = root.path().join("script.jsonl");
        fs::write(&path, script).unwrap();
        Self::with_root(root, &path, flags)
    }

    /// Сценарий с коротким сроком адаптера: ответ двойника можно удержать
    /// дольше срока, не дожидаясь производственного таймера.
    fn scripted_with_deadline(script: &str, flags: &[&str], deadline: Duration) -> Self {
        let root = TempDir::new().unwrap();
        let path = root.path().join("script.jsonl");
        fs::write(&path, script).unwrap();
        Self::with_root_deadline(root, &path, flags, deadline)
    }

    fn with_root(root: TempDir, script: &Path, flags: &[&str]) -> Self {
        Self::with_root_deadline(root, script, flags, Duration::from_secs(10))
    }

    fn with_root_deadline(
        root: TempDir,
        script: &Path,
        flags: &[&str],
        deadline: Duration,
    ) -> Self {
        let data = root.path().join("data");
        let exec = data.join("executions/one");
        let work = root.path().join("work");
        let owner = root.path().join("owner");
        let home = root.path().join("home");
        let package = root.path().join("pi-package");
        for dir in [&exec, &work, &owner, &home, &package] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(
            package.join("package.json"),
            json!({"name":"@earendil-works/pi-coding-agent","version":"1.7.0"}).to_string(),
        )
        .unwrap();
        let log = root.path().join("fake.log");
        let wrapper = root.path().join("node");
        let fake = env!("CARGO_BIN_EXE_fake-pi");
        let script = script.to_string_lossy();
        let log_text = log.to_string_lossy();
        let mut extra = String::new();
        for flag in flags {
            extra.push(' ');
            extra.push_str(flag);
        }
        let body = format!(
            "#!/bin/sh\nexec '{fake}' --script '{script}' --log '{log_text}'{extra} \"$@\"\n"
        );
        fs::write(&wrapper, body).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = PiConfig {
            executable: PathBuf::from(fake),
            agent_dir: Some(owner),
            package_dir: Some(package),
            node: Some(wrapper),
            ..PiConfig::default()
        };
        let adapter = PiAdapter::new(cfg.clone(), exec.clone(), deadline)
            .with_ready_wait(WAIT)
            .with_data_dir(data.clone())
            .with_env(vec![("HOME".into(), home.clone().into_os_string())]);
        let spec = StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 1,
            workdir: work.clone(),
            native_conversation_id: None,
            profile: "pi".into(),
            model: "mock/m".into(),
            effort: "low".into(),
            permission_mode: "owner".into(),
            instructions: instructions(),
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        };
        Self {
            _root: root,
            data,
            exec,
            home,
            cfg,
            adapter,
            group: TreeContainment::new().unwrap(),
            spec,
            log,
        }
    }

    fn fixture(name: &str) -> Self {
        Self::new(&evidence_path(name), &[])
    }

    /// Новый процесс на том же файле сессии, как после «Возобновить» и после
    /// перезапуска воркера: новое исполнение и новый адаптер, всё остальное прежнее.
    async fn resume(&mut self, session: &str) {
        self.adapter = PiAdapter::new(self.cfg.clone(), self.exec.clone(), Duration::from_secs(10))
            .with_ready_wait(WAIT)
            .with_data_dir(self.data.clone())
            .with_env(vec![("HOME".into(), self.home.clone().into_os_string())]);
        self.spec.execution_id = Uuid::now_v7();
        self.spec.native_conversation_id = Some(session.to_owned());
        let started = self.start_ok().await;
        assert_eq!(started.native_conversation_id, session);
    }

    /// Один ход до конца: ввод принят, Pi отчитался и снова ждёт ввод.
    async fn turn(&mut self, text: &str) -> Vec<AdapterEvent> {
        assert!(matches!(
            self.transmit(&self.input(text)).await,
            TransmitOutcome::Accepted(_)
        ));
        let (end, events) = self.until_finished().await;
        assert_eq!(end, RunEnd::Completed);
        self.expect_awaiting_input().await;
        events
    }

    async fn start(&mut self) -> Result<Started, AdapterError> {
        tokio::time::timeout(WAIT, self.adapter.start(&self.spec, &self.group))
            .await
            .expect("start must finish")
    }

    async fn start_ok(&mut self) -> Started {
        self.start().await.expect("start")
    }

    async fn fail_reason(&mut self) -> &'static str {
        match self.start().await {
            Err(AdapterError::StartFailed(reason)) => reason,
            other => panic!("start must fail: {other:?}"),
        }
    }

    async fn event(&mut self) -> AdapterEvent {
        tokio::time::timeout(WAIT, self.adapter.next_event())
            .await
            .expect("adapter event")
    }

    async fn close(&mut self) {
        tokio::time::timeout(WAIT, self.adapter.close(CloseMode::Graceful, &self.group))
            .await
            .expect("close must finish")
            .expect("close");
    }

    fn input(&self, text: &str) -> Transmission {
        Transmission {
            command_id: Uuid::now_v7(),
            attempt: 1,
            text: text.into(),
            files: vec![],
            settings: None,
        }
    }

    async fn transmit(&mut self, input: &Transmission) -> TransmitOutcome {
        tokio::time::timeout(WAIT, self.adapter.transmit(input, &self.group))
            .await
            .expect("transmit must finish")
    }

    async fn until_request(&mut self) -> (String, Value, Vec<AdapterEvent>) {
        let mut events = Vec::new();
        loop {
            let event = self.event().await;
            if let AdapterEvent::RequestOpened {
                request_id,
                kind,
                payload,
            } = &event
            {
                assert_eq!(kind, "permission");
                let (request_id, payload) = (request_id.clone(), payload.clone());
                events.push(event);
                return (request_id, payload, events);
            }
            events.push(event);
        }
    }

    async fn until_question(&mut self) -> (String, Value, Vec<AdapterEvent>) {
        let mut events = Vec::new();
        loop {
            let event = self.event().await;
            if let AdapterEvent::RequestOpened {
                request_id,
                kind,
                payload,
            } = &event
            {
                assert_eq!(kind, "question");
                let (request_id, payload) = (request_id.clone(), payload.clone());
                events.push(event);
                return (request_id, payload, events);
            }
            events.push(event);
        }
    }

    async fn until_finished(&mut self) -> (RunEnd, Vec<AdapterEvent>) {
        let mut events = Vec::new();
        loop {
            let event = self.event().await;
            let done = matches!(event, AdapterEvent::RunFinished { .. });
            events.push(event);
            if done {
                let end = events
                    .iter()
                    .find_map(|event| match event {
                        AdapterEvent::RunFinished { end, .. } => Some(*end),
                        _ => None,
                    })
                    .unwrap();
                return (end, events);
            }
        }
    }

    /// Сразу за `RunFinished` адаптер отдаёт готовность к вводу: без неё
    /// супервизор не передаст следующий ввод.
    async fn expect_awaiting_input(&mut self) {
        match self.event().await {
            AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                ..
            } => {}
            other => panic!("expected Phase::AwaitingInput after RunFinished, got {other:?}"),
        }
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame.get("fake_pi_start").is_none())
            .collect()
    }

    /// Все записи журнала двойника по порядку: запуски процессов и кадры RPC.
    fn log_frames(&self) -> Vec<Value> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    fn starts(&self) -> Vec<Vec<Value>> {
        self.log_frames()
            .into_iter()
            .filter_map(|frame| {
                frame
                    .pointer("/fake_pi_start/args")
                    .and_then(Value::as_array)
                    .cloned()
            })
            .collect()
    }
}

/// Опросить `next_event` один раз и бросить будущее, если оно ещё не готово:
/// так `ready_adapter_event` проверяет готовые события в сопровождении.
async fn poll_once(adapter: &mut PiAdapter) -> Option<AdapterEvent> {
    tokio::select! {
        biased;
        event = adapter.next_event() => Some(event),
        () = std::future::ready(()) => None,
    }
}

async fn write_line(writer: &mut (impl AsyncWriteExt + Unpin), value: &Value) {
    let mut line = value.to_string();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.expect("write");
    writer.flush().await.expect("flush");
}

async fn read_json(reader: &mut BufReader<impl tokio::io::AsyncReadExt + Unpin>) -> Value {
    let mut line = String::new();
    let bytes = tokio::time::timeout(WAIT, reader.read_line(&mut line))
        .await
        .expect("read timeout")
        .expect("read");
    assert!(bytes > 0, "unexpected EOF");
    serde_json::from_str(&line).expect("json line")
}

fn allow() -> DecisionPayload {
    DecisionPayload::Permission {
        behavior: PermissionBehavior::Allow,
        message: None,
    }
}

fn deny() -> DecisionPayload {
    DecisionPayload::Permission {
        behavior: PermissionBehavior::Deny,
        message: None,
    }
}

fn question(answers: Vec<(&str, AnswerValue)>) -> DecisionPayload {
    let answers = answers
        .into_iter()
        .map(|(id, value)| (id.to_owned(), value))
        .collect();
    DecisionPayload::Question { answers }
}

fn single(value: &str) -> AnswerValue {
    AnswerValue::Single(value.to_owned())
}

fn multiple(values: &[&str]) -> AnswerValue {
    AnswerValue::Multiple(values.iter().map(|value| (*value).to_owned()).collect())
}

/// Кадры `extension_ui_response`, которые адаптер записал в stdin двойника.
fn dialogs(bench: &Bench) -> Vec<Value> {
    bench
        .log_frames()
        .into_iter()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("extension_ui_response"))
        .collect()
}

/// Уведомление `ask_user` в том виде, в каком его пишет гейт. Nonce и пути
/// двойник подменяет на свои.
fn ask_user_notice(tool_call_id: &str) -> Value {
    json!({
        "type": "extension_ui_request",
        "id": "notify-1",
        "method": "notify",
        "notifyType": "info",
        "message": json!({
            "marker": "canterlot.question",
            "nonce": "0123456789abcdef0123456789abcdef",
            "toolCallId": tool_call_id,
            "questions": [
                {
                    "id": "q0",
                    "text": "Which branch?",
                    "header": "",
                    "options": [{"label": "main"}, {"label": "release"}],
                    "multi_select": false,
                    "allow_custom": false,
                },
                {
                    "id": "q1",
                    "text": "Why?",
                    "header": "",
                    "options": [],
                    "multi_select": false,
                    "allow_custom": true,
                },
            ],
            "agent": "orchestrator",
        })
        .to_string(),
    })
}

/// Уведомление `todo_write` в том виде, в каком его пишет гейт после проверки входа.
fn todo_notice(tool_call_id: &str, items: Value) -> Value {
    json!({
        "type": "extension_ui_request",
        "id": "notify-todo",
        "method": "notify",
        "notifyType": "info",
        "message": json!({
            "marker": "canterlot.todo",
            "nonce": "0123456789abcdef0123456789abcdef",
            "toolName": "todo_write",
            "toolCallId": tool_call_id,
            "items": items,
        })
        .to_string(),
    })
}

fn question_answer_notice(tool_call_id: &str) -> Value {
    json!({
        "type": "extension_ui_request",
        "id": "notify-2",
        "method": "notify",
        "notifyType": "info",
        "message": json!({
            "marker": "canterlot.answer",
            "nonce": "0123456789abcdef0123456789abcdef",
            "toolCallId": tool_call_id,
        })
        .to_string(),
    })
}

fn question_dialog(id: &str, method: &str, options: Value) -> Value {
    json!({
        "type": "extension_ui_request",
        "id": id,
        "method": method,
        "title": "canterlot.question:0123456789abcdef0123456789abcdef",
        "options": options,
    })
}

async fn decide(bench: &mut Bench, request_id: &str, decision: DecisionPayload) -> DecisionOutcome {
    tokio::time::timeout(WAIT, bench.adapter.deliver_decision(request_id, &decision))
        .await
        .expect("decision must finish")
}

fn gate_notice_message(tool_call_id: &str, runtime: &str, dialog_id: &str) -> String {
    json!({
        "marker": "canterlot.gate",
        "nonce": "0123456789abcdef0123456789abcdef",
        "generation": 1,
        "runtime": runtime,
        "mode": "ask",
        "toolCallId": tool_call_id,
        "parentToolCallId": null,
        "toolName": "bash",
        "input": {"command": "printf GATED"},
        "decision": "ask",
        "dialogId": dialog_id,
    })
    .to_string()
}

fn prompt_step(runtime: &str, seq: u64, dialog_id: &str, answer: bool, stale: bool) -> String {
    let message = gate_notice_message("call_1", runtime, dialog_id);
    let mut frames = vec![
        json!({"type": "response", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "extension_ui_request", "id": format!("runtime-{runtime}"),
               "method": "setStatus", "statusKey": "canterlot-runtime",
               "statusText": format!("{runtime}:{seq}")}),
        json!({"type": "agent_start"}),
        json!({"type": "tool_execution_start", "toolCallId": "call_1",
               "toolName": "bash", "args": {"command": "printf GATED"}}),
        json!({"type": "extension_ui_request", "id": "note-1", "method": "notify",
               "message": message, "notifyType": "info"}),
        json!({"type": "extension_ui_request", "id": format!("ui-{dialog_id}"),
               "method": "confirm",
               "title": "canterlot.permission:0123456789abcdef0123456789abcdef",
               "message": message}),
    ];
    if stale {
        let old = gate_notice_message("call_1", "runtime-test", "dialog-1");
        frames.push(json!({"type": "extension_ui_request", "id": "old-runtime",
               "method": "setStatus", "statusKey": "canterlot-runtime",
               "statusText": "runtime-test:1"}));
        frames.push(json!({"type": "extension_ui_request", "id": "old-note",
               "method": "notify", "message": old, "notifyType": "info"}));
        frames.push(json!({"type": "extension_ui_request", "id": "old-ack",
               "method": "notify",
               "message": json!({
                   "marker": "canterlot.decision",
                   "nonce": "0123456789abcdef0123456789abcdef",
                   "generation": 1,
                   "runtime": "runtime-test",
                   "dialogId": "dialog-1",
                   "toolCallId": "call_1",
                   "allowed": false,
               }).to_string(),
               "notifyType": "info"}));
        frames.push(json!({"type": "extension_ui_request", "id": "old-todo",
               "method": "notify",
               "message": json!({
                   "marker": "canterlot.todo",
                   "nonce": "0123456789abcdef0123456789abcdef",
                   "runtime": "runtime-test",
                   "toolName": "todo_write",
                   "toolCallId": "call_1",
                   "items": [{"content": "STALE", "status": "pending"}],
               }).to_string(),
               "notifyType": "info"}));
    }
    if !answer {
        frames.push(json!({"type": "agent_settled", "aborted": false}));
    }
    frames
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn decision_step(runtime: &str, dialog_id: &str) -> String {
    [
        json!({"type": "extension_ui_request", "id": "ack-1", "method": "notify",
               "message": json!({
                   "marker": "canterlot.decision",
                   "nonce": "0123456789abcdef0123456789abcdef",
                   "generation": 1,
                   "runtime": runtime,
                   "dialogId": dialog_id,
                   "toolCallId": "call_1",
                   "allowed": true,
               }).to_string(),
               "notifyType": "info"}),
        json!({"type": "tool_execution_end", "toolCallId": "call_1",
               "toolName": "bash",
               "result": {"content": [], "details": {}}, "isError": false}),
        json!({"type": "agent_settled", "aborted": false}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n")
}

#[tokio::test]
async fn a_new_runtime_closes_the_old_request_and_reopens_a_reused_call_id() {
    let script = format!(
        "> {}\n{}\n> {}\n{}\n> {}\n{}\n",
        json!({"id": "c0", "type": "prompt", "message": "first"}),
        prompt_step("runtime-test", 1, "dialog-1", false, false),
        json!({"id": "c1", "type": "prompt", "message": "second"}),
        prompt_step("runtime-test-2", 2, "dialog-2", true, true),
        json!({"type": "extension_ui_response", "id": "ui-dialog-2", "confirmed": true}),
        decision_step("runtime-test-2", "dialog-2"),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;

    let input = bench.input("first");
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    let (_, events) = bench.until_finished().await;
    let first = events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::RequestOpened { request_id, .. } => Some(request_id.clone()),
            _ => None,
        })
        .expect("the first turn opens a permission card");

    let input = bench.input("second");
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    let mut closed = false;
    let mut reopened = None;
    loop {
        match bench.event().await {
            AdapterEvent::RequestClosed { request_id, reason } => {
                assert_eq!(request_id, first);
                assert_eq!(reason, "session_replaced");
                closed = true;
            }
            AdapterEvent::RequestOpened { request_id, .. } => {
                reopened = Some(request_id);
                break;
            }
            AdapterEvent::RunFinished { .. } => break,
            _ => {}
        }
    }
    assert!(closed, "the pending card of the old runtime must close");
    let reopened = reopened.expect("a reused call id opens a new card");
    assert_ne!(reopened, first);

    assert!(matches!(
        decide(&mut bench, &reopened, allow()).await,
        DecisionOutcome::Applied(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::TodoUpdated { .. })),
        "a stale todo notice reached the translator: {events:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn ask_allow_opens_a_card_and_applies_the_decision() {
    let mut bench = Bench::fixture("gate_ask_allow");
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Run the gated tool")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, payload, before_decision) = bench.until_request().await;
    assert_eq!(payload["tool_name"], "bash");
    assert_eq!(payload["command"], "printf GATE_ALLOW");
    assert!(
        before_decision.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                approved_by: None,
                ..
            }
        )),
        "готовый вызов виден до ответа владельца, иначе ожидание попадёт в генерацию"
    );
    assert!(matches!(
        decide(&mut bench, &request_id, allow()).await,
        DecisionOutcome::Applied(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. } if text == "GATE_ALLOW"
    )));
    bench.close().await;
}

#[tokio::test]
async fn ask_deny_shows_a_blocked_card_and_the_turn_goes_on() {
    let mut bench = Bench::fixture("gate_ask_deny");
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Run the gated tool")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, payload, _) = bench.until_request().await;
    assert_eq!(payload["command"], "printf GATE_DENY");
    assert!(matches!(
        decide(&mut bench, &request_id, deny()).await,
        DecisionOutcome::Applied(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. } if text == "denied by the owner"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary == "bash, declined"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary == "error"
    )));
    bench.close().await;
}

#[tokio::test]
async fn read_only_blocks_without_a_request() {
    let mut bench = Bench::fixture("gate_read_only");
    bench.spec.permission_mode = "read_only".into();
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Run the gated tool")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. }
            if text == "read-only mode: bash is not allowed"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary == "bash, declined"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary == "error"
    )));
    bench.close().await;
}

#[tokio::test]
async fn read_only_write_refusal_is_declined_with_the_gate_reason() {
    let input = json!({"path": "draft.txt", "content": "mock"});
    let notice = json!({
        "marker": "canterlot.gate",
        "nonce": "0123456789abcdef0123456789abcdef",
        "generation": 1,
        "mode": "read_only",
        "toolCallId": "call-write",
        "parentToolCallId": null,
        "toolName": "write",
        "input": input,
        "decision": "deny",
    });
    let script = format!(
        "> {}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        json!({"type": "prompt", "message": "Write a file"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "tool_execution_start", "toolCallId": "call-write",
               "toolName": "write", "args": input}),
        json!({"type": "extension_ui_request", "id": "notice-write", "method": "notify",
               "notifyType": "info", "message": notice.to_string()}),
        json!({"type": "tool_execution_end", "toolCallId": "call-write", "toolName": "write",
               "result": {"content": [{"type": "text", "text": "read-only mode: write is not allowed"}]},
               "isError": true}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.spec.permission_mode = "read_only".into();
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Write a file")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. }
            if text == "read-only mode: write is not allowed"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary == "write, declined"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary == "error"
    )));
    bench.close().await;
}

#[tokio::test]
async fn todo_write_full_snapshot_gives_one_update_in_the_main_lane() {
    let items = json!([
        {"content": "Прочитать вход", "status": "completed"},
        {"content": "Написать тест", "status": "in_progress"},
        {"content": "Отменить лишнее", "status": "cancelled"},
        {"content": "Отправить отчёт", "status": "pending"},
    ]);
    let script = format!(
        "> {}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        json!({"type": "prompt", "message": "List tasks"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "tool_execution_start", "toolCallId": "call_todo",
               "toolName": "todo_write", "args": {"todos": items}}),
        todo_notice("call_todo", items),
        json!({"type": "tool_execution_end", "toolCallId": "call_todo",
               "toolName": "todo_write",
               "result": {"content": [{"type": "text", "text": "Task list updated"}],
                          "details": {"count": 4}},
               "isError": false, "durationMs": 3}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("List tasks")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let updates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::TodoUpdated { lane, items } => Some((*lane, items)),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 1, "one completed call gives one list");
    let (lane, items) = updates[0];
    assert_eq!(lane, None, "Pi has no subagent lanes");
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].text, "Прочитать вход");
    assert_eq!(items[0].status, TodoStatus::Completed);
    assert_eq!(items[1].status, TodoStatus::InProgress);
    assert_eq!(items[2].status, TodoStatus::Cancelled);
    assert_eq!(items[3].status, TodoStatus::Pending);
    bench.close().await;
}

// Неподтверждённая отрицательная квитанция с тем же id вызова не должна
// помечать новый вызов отказанным до проверки гейта: иначе доверенный
// todo_write теряет список, хотя вызов успешен.
#[tokio::test]
async fn an_unmatched_negative_ack_does_not_suppress_a_trusted_todo() {
    let stale = json!({
        "type": "extension_ui_request",
        "id": "stale-ack",
        "method": "notify",
        "message": json!({
            "marker": "canterlot.decision",
            "nonce": "0123456789abcdef0123456789abcdef",
            "generation": 1,
            "runtime": "runtime-test",
            "dialogId": "dialog-stale",
            "toolCallId": "call_todo",
            "allowed": false,
        })
        .to_string(),
        "notifyType": "info",
    });
    let todo = json!({
        "type": "extension_ui_request",
        "id": "todo",
        "method": "notify",
        "message": json!({
            "marker": "canterlot.todo",
            "nonce": "0123456789abcdef0123456789abcdef",
            "runtime": "runtime-test",
            "toolName": "todo_write",
            "toolCallId": "call_todo",
            "items": [{"content": "TRUSTED", "status": "pending"}],
        })
        .to_string(),
        "notifyType": "info",
    });
    let script = [
        r#"> {"id":"c0","type":"prompt","message":"todo"}"#.to_owned(),
        json!({"type": "response", "command": "prompt", "success": true,
               "data": {"disposition": "started"}})
        .to_string(),
        json!({"type": "agent_start"}).to_string(),
        json!({"type": "tool_execution_start", "toolCallId": "call_todo",
               "toolName": "todo_write", "args": {"todos": []}})
        .to_string(),
        stale.to_string(),
        todo.to_string(),
        json!({"type": "tool_execution_end", "toolCallId": "call_todo",
               "toolName": "todo_write", "durationMs": 1,
               "result": {"content": [], "details": {}}, "isError": false})
        .to_string(),
        json!({"type": "agent_settled", "aborted": false}).to_string(),
    ]
    .join("\n");
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    let input = bench.input("todo");
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let items = events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::TodoUpdated { items, .. } => Some(items.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a trusted todo survives an unmatched negative ack: {events:?}"));
    assert_eq!(items[0].text, "TRUSTED");
    bench.close().await;
}

#[tokio::test]
async fn interrupt_after_a_todo_notice_drops_the_pending_snapshot() {
    let first = json!([{"content": "До прерывания", "status": "completed"}]);
    let second = json!([{"content": "После прерывания", "status": "pending"}]);
    let script = format!(
        "> {}\n{}\n{}\n{}\n{}\n{}\n{}\n> {}\n{}\n{}\n{}\n{}\n{}\n> {}\n{}\n{}\n{}\n",
        json!({"type": "prompt", "message": "First"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "tool_execution_start", "toolCallId": "call_todo_1",
               "toolName": "todo_write", "args": {"todos": first}}),
        todo_notice("call_todo_1", first),
        json!({"type": "tool_execution_end", "toolCallId": "call_todo_1",
               "toolName": "todo_write", "result": {"content": [], "details": {}},
               "isError": false, "durationMs": 2}),
        json!({"type": "agent_settled", "aborted": false}),
        json!({"type": "prompt", "message": "Second"}),
        json!({"type": "response", "id": "c1", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "tool_execution_start", "toolCallId": "call_todo_2",
               "toolName": "todo_write", "args": {"todos": second}}),
        todo_notice("call_todo_2", second.clone()),
        json!({"type": "tool_execution_update", "toolCallId": "call_todo_2",
               "toolName": "todo_write", "args": {"todos": second},
               "partialResult": {"content": []}}),
        json!({"type": "abort"}),
        json!({"type": "response", "id": "a0", "command": "abort", "success": true,
               "data": null}),
        json!({"type": "tool_execution_end", "toolCallId": "call_todo_2",
               "toolName": "todo_write", "result": {"content": [], "details": {}},
               "isError": false, "durationMs": 2}),
        json!({"type": "agent_settled", "aborted": true}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("First")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, first_events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let completed = first_events
        .iter()
        .filter(|event| matches!(event, AdapterEvent::TodoUpdated { .. }))
        .count();
    assert_eq!(completed, 1, "{first_events:?}");
    bench.expect_awaiting_input().await;

    assert!(matches!(
        bench.transmit(&bench.input("Second")).await,
        TransmitOutcome::Accepted(_)
    ));
    let mut pending = Vec::new();
    loop {
        let event = bench.event().await;
        let result_block = matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolResult,
                ..
            }
        );
        pending.push(event);
        if result_block {
            break;
        }
    }
    assert!(matches!(
        bench.adapter.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    let (end, rest) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Interrupted);
    pending.extend(rest);
    let updates = pending
        .iter()
        .filter(|event| matches!(event, AdapterEvent::TodoUpdated { .. }))
        .count();
    assert_eq!(
        updates, 0,
        "a snapshot after the interrupt must not apply: {pending:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn interrupt_drops_a_pending_permission_request_without_closing_it_twice() {
    let mut bench = Bench::fixture("gate_interrupt");
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Run the gated tool")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, _, _) = bench.until_request().await;
    assert!(matches!(
        bench.adapter.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Interrupted);
    // Карточку закрывает супервизор: адаптер второй `RequestClosed` не шлёт.
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestClosed { .. }))
    );
    assert!(matches!(
        decide(&mut bench, &request_id, allow()).await,
        DecisionOutcome::NotApplied(reason) if reason == "request_not_pending"
    ));
    bench.close().await;
}

#[tokio::test]
async fn ask_user_round_trip_delivers_the_answers() {
    let script = format!(
        "> {}\n{}\n{}\n{}\n{}\n{}\n> {}\n> {}\n{}\n{}\n",
        json!({"type": "prompt", "message": "Ask"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        ask_user_notice("call-q"),
        question_dialog("qd0", "select", json!(["main", "release"])),
        question_dialog("qd1", "input", json!([])),
        json!({"type": "extension_ui_response", "id": "qd0", "value": "release"}),
        json!({"type": "extension_ui_response", "id": "qd1", "value": "because"}),
        question_answer_notice("call-q"),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Ask")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, payload, _) = bench.until_question().await;
    assert_eq!(payload["questions"][0]["text"], "Which branch?");
    assert_eq!(payload["questions"][1]["allow_custom"], true);
    let decision = question(vec![("q0", single("release")), ("q1", single("because"))]);
    match decide(&mut bench, &request_id, decision).await {
        DecisionOutcome::Applied(_) => {}
        DecisionOutcome::NotApplied(reason) => panic!("not applied: {reason}"),
        DecisionOutcome::Undetermined => panic!("undetermined"),
    }
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let written = dialogs(&bench);
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "qd0" && frame["value"] == "release"),
        "{written:?}"
    );
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "qd1" && frame["value"] == "because"),
        "{written:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn ask_user_multi_select_sends_a_json_array() {
    let mut notice = ask_user_notice("call-q");
    let message: Value =
        serde_json::from_str(notice["message"].as_str().expect("notice text")).unwrap();
    let mut message = message;
    message["questions"] = json!([{
        "id": "q0",
        "text": "Pick many",
        "header": "",
        "options": [{"label": "main"}, {"label": "release"}],
        "multi_select": true,
        "allow_custom": false,
    }]);
    notice["message"] = json!(message.to_string());
    let script = format!(
        "> {}\n{}\n{}\n{}\n{}\n> {}\n{}\n{}\n",
        json!({"type": "prompt", "message": "Ask"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        notice,
        question_dialog("qd0", "select", json!(["main", "release"])),
        json!({"type": "extension_ui_response", "id": "qd0"}),
        question_answer_notice("call-q"),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Ask")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, _, _) = bench.until_question().await;
    let decision = question(vec![("q0", multiple(&["main", "release"]))]);
    match decide(&mut bench, &request_id, decision).await {
        DecisionOutcome::Applied(_) => {}
        DecisionOutcome::NotApplied(reason) => panic!("not applied: {reason}"),
        DecisionOutcome::Undetermined => panic!("undetermined"),
    }
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let written = dialogs(&bench);
    assert!(
        written.iter().any(|frame| {
            frame["value"]
                .as_str()
                .and_then(|value| serde_json::from_str::<Value>(value).ok())
                == Some(json!(["main", "release"]))
        }),
        "{written:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn a_foreign_confirm_becomes_a_yes_no_question_and_is_answered() {
    let script = format!(
        "> {}\n{}\n{}\n{}\n> {}\n{}\n",
        json!({"type": "prompt", "message": "Deploy"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "extension_ui_request", "id": "ext-1", "method": "confirm",
               "title": "Deploy?", "message": "Push to production"}),
        json!({"type": "extension_ui_response", "id": "ext-1"}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Deploy")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, payload, _) = bench.until_question().await;
    assert_eq!(payload["questions"][0]["header"], "Deploy?");
    assert_eq!(payload["questions"][0]["text"], "Push to production");
    assert_eq!(payload["questions"][0]["options"][0]["label"], "Да");
    assert!(matches!(
        decide(
            &mut bench,
            &request_id,
            question(vec![("confirm", single("Да"))])
        )
        .await,
        DecisionOutcome::Applied(_)
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let written = dialogs(&bench);
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "ext-1" && frame["confirmed"] == true),
        "{written:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn a_foreign_select_becomes_an_options_question() {
    let script = format!(
        "> {}\n{}\n{}\n{}\n> {}\n{}\n",
        json!({"type": "prompt", "message": "Pick"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "extension_ui_request", "id": "ext-2", "method": "select",
               "title": "Pick a branch", "options": ["main", "release"]}),
        json!({"type": "extension_ui_response", "id": "ext-2"}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Pick")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, payload, _) = bench.until_question().await;
    assert_eq!(payload["questions"][0]["text"], "Pick a branch");
    assert_eq!(payload["questions"][0]["options"][1]["label"], "release");
    assert!(matches!(
        decide(
            &mut bench,
            &request_id,
            question(vec![("select", single("release"))])
        )
        .await,
        DecisionOutcome::Applied(_)
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let written = dialogs(&bench);
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "ext-2" && frame["value"] == "release"),
        "{written:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn a_foreign_input_becomes_a_free_text_question() {
    let script = format!(
        "> {}\n{}\n{}\n{}\n> {}\n{}\n",
        json!({"type": "prompt", "message": "Name"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "extension_ui_request", "id": "ext-3", "method": "input",
               "title": "Commit message", "placeholder": "message"}),
        json!({"type": "extension_ui_response", "id": "ext-3"}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Name")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, payload, _) = bench.until_question().await;
    assert_eq!(payload["questions"][0]["text"], "Commit message");
    assert_eq!(payload["questions"][0]["allow_custom"], true);
    assert!(matches!(
        decide(
            &mut bench,
            &request_id,
            question(vec![("input", single("fix the bug"))])
        )
        .await,
        DecisionOutcome::Applied(_)
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let written = dialogs(&bench);
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "ext-3" && frame["value"] == "fix the bug"),
        "{written:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn an_oversized_foreign_select_is_cancelled_with_a_diagnostic() {
    let options: Vec<String> = (0..=50).map(|index| format!("option {index}")).collect();
    let script = format!(
        "> {}\n{}\n{}\n{}\n> {}\n{}\n",
        json!({"type": "prompt", "message": "Pick"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "extension_ui_request", "id": "ext-4", "method": "select",
               "title": "Too many", "options": options}),
        json!({"type": "extension_ui_response", "id": "ext-4"}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Pick")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic { kind, .. } if *kind == "foreign_dialog_refused"
    )));
    let written = dialogs(&bench);
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "ext-4" && frame["cancelled"] == true),
        "{written:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn a_foreign_dialog_during_the_start_rpc_wait_is_cancelled() {
    let mut bench = Bench::new(&evidence_path("turn"), &["--foreign-during-start"]);
    bench.start_ok().await;
    // Квитанция об отмене пишется в журнал двойника, когда он дочитает stdin:
    // штатное закрытие даёт этот сигнал без ожидания по часам.
    bench.close().await;
    let written = dialogs(&bench);
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "start-dialog" && frame["cancelled"] == true),
        "{written:?}"
    );
}

#[tokio::test]
async fn interrupt_while_a_question_is_open_cancels_it_once() {
    let script = format!(
        "> {}\n{}\n{}\n{}\n{}\n> {}\n> {}\n{}\n{}\n",
        json!({"type": "prompt", "message": "Ask"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        ask_user_notice("call-q"),
        question_dialog("qd0", "select", json!(["main", "release"])),
        json!({"type": "extension_ui_response", "id": "qd0"}),
        json!({"type": "abort"}),
        json!({"type": "response", "command": "abort", "success": true, "data": null}),
        json!({"type": "agent_settled", "aborted": true}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Ask")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, _, _) = bench.until_question().await;
    assert!(matches!(
        bench.adapter.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Interrupted);
    let written = dialogs(&bench);
    assert_eq!(
        written.iter().filter(|frame| frame["id"] == "qd0").count(),
        1,
        "{written:?}"
    );
    assert!(
        written
            .iter()
            .any(|frame| frame["id"] == "qd0" && frame["cancelled"] == true)
    );
    assert!(matches!(
        decide(
            &mut bench,
            &request_id,
            question(vec![("q0", single("main"))])
        )
        .await,
        DecisionOutcome::NotApplied(reason) if reason == "request_not_pending"
    ));
    bench.close().await;
}

#[tokio::test]
async fn start_new_session_reports_session_file_as_native_id() {
    let mut bench = Bench::fixture("turn");
    let started = bench.start_ok().await;
    let path = PathBuf::from(&started.native_conversation_id);
    assert!(path.is_file(), "{}", path.display());
    assert!(path.starts_with(bench.data.join("pi-sessions")));
    assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("jsonl"));
    bench.close().await;
}

fn start_args(bench: &Bench) -> String {
    fs::read_to_string(&bench.log)
        .unwrap_or_default()
        .lines()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .and_then(|frame| frame.pointer("/fake_pi_start/args").cloned())
        .map(|args| args.to_string())
        .expect("fake_pi_start with args")
}

#[tokio::test]
async fn isolated_start_always_passes_no_approve_and_writes_our_server_only() {
    let mut bench = Bench::fixture("turn");
    bench.spec.instructions.mode = InstructionMode::Owner;
    bench.spec.isolate_mcp = true;
    bench.start_ok().await;
    let args = start_args(&bench);
    assert!(args.contains("--no-approve"), "{args}");
    let config: Value =
        serde_json::from_slice(&fs::read(bench.exec.join("pi-agent/mcp.json")).expect("mcp.json"))
            .unwrap();
    let servers: Vec<&str> = config["mcpServers"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(servers, ["canterlot"]);
    let secret = config["mcpServers"]["canterlot"]["env"]["CANTERLOT_MCP_SECRET"]
        .as_str()
        .expect("relay secret");
    assert!(!args.contains(secret), "relay secret leaked into argv");
    assert!(
        !bench
            .requests()
            .iter()
            .any(|frame| frame.to_string().contains(secret)),
        "relay secret leaked into frames"
    );
    let control: Value =
        serde_json::from_slice(&fs::read(bench.exec.join("pi-control.json")).unwrap()).unwrap();
    assert_eq!(control["isolated"], true);
    assert_eq!(control["mcp_allowed"], json!(["mcp__canterlot"]));
    assert!(
        control["free_tools"]
            .to_string()
            .contains("mcp__canterlot__")
    );
    let executions = fs::canonicalize(bench.data.join("executions")).unwrap();
    assert!(
        control["protected_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path.as_str().map(PathBuf::from).as_ref() == Some(&executions)),
        "{}",
        control["protected_paths"]
    );
    bench.close().await;
}

#[tokio::test]
async fn side_chat_is_isolated_even_without_the_flag() {
    let mut bench = Bench::fixture("turn");
    bench.spec.instructions.mode = InstructionMode::Owner;
    bench.spec.fork = Some(canterlot_worker::adapter::ForkSpec {
        parent_native_id: "/srv/pi-test/parent.jsonl".into(),
        cut: None,
        side_mcp: true,
    });
    let owner = bench.cfg.agent_dir.clone().unwrap();
    fs::write(
        owner.join("mcp.json"),
        json!({"mcpServers": {"context7": {"command": "/bin/true"}}}).to_string(),
    )
    .unwrap();
    bench.start_ok().await;
    let args = start_args(&bench);
    assert!(args.contains("--no-approve"), "{args}");
    let config: Value =
        serde_json::from_slice(&fs::read(bench.exec.join("pi-agent/mcp.json")).unwrap()).unwrap();
    let servers: Vec<&str> = config["mcpServers"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(servers, ["canterlot"]);
    bench.close().await;
}

#[tokio::test]
async fn owner_mode_without_isolation_keeps_project_trust() {
    let mut bench = Bench::fixture("turn");
    bench.spec.instructions.mode = InstructionMode::Owner;
    bench.start_ok().await;
    let args = start_args(&bench);
    assert!(!args.contains("--no-approve"), "{args}");
    bench.close().await;
}

#[tokio::test]
async fn clean_start_passes_the_computed_context_through_append_system_prompt() {
    let mut bench = Bench::fixture("turn");
    let work = bench.spec.workdir.clone();
    fs::create_dir_all(work.join(".git")).unwrap();
    fs::create_dir_all(work.join("sub")).unwrap();
    fs::write(work.join("AGENTS.md"), "ROOT_CANARY").unwrap();
    fs::write(work.join("sub/CLAUDE.md"), "SUB_CANARY").unwrap();
    fs::write(bench.home.join("CLAUDE.md"), "HOME_CANARY").unwrap();
    bench.spec.workdir = work.join("sub");
    let owner = bench.cfg.agent_dir.clone().unwrap();
    fs::write(owner.join("AGENTS.md"), "OWNER_CANARY").unwrap();
    bench.start_ok().await;

    let args = bench.starts().pop().expect("start args");
    assert!(
        args.iter()
            .any(|arg| arg.as_str() == Some("--no-context-files")),
        "{args:?}"
    );
    let path = arg_value(&args, "--append-system-prompt").expect("append-system-prompt");
    assert_eq!(
        PathBuf::from(&path),
        bench.exec.join("canterlot-instructions.md")
    );
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("ROOT_CANARY"), "{text}");
    assert!(text.contains("SUB_CANARY"), "{text}");
    assert!(text.contains("path=\"AGENTS.md\""), "{text}");
    assert!(text.contains("path=\"sub/CLAUDE.md\""), "{text}");
    assert!(!text.contains("OWNER_CANARY"), "{text}");
    assert!(!text.contains("HOME_CANARY"), "{text}");
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(
        !bench.exec.join("pi-agent/AGENTS.md").exists(),
        "clean must not write the preset into the agent dir"
    );
    bench.close().await;
}

#[tokio::test]
async fn preset_start_appends_its_text_after_the_computed_context() {
    let mut bench = Bench::fixture("turn");
    let work = bench.spec.workdir.clone();
    fs::create_dir_all(work.join(".git")).unwrap();
    fs::write(work.join("AGENTS.md"), "ROOT_CANARY").unwrap();
    bench.spec.instructions = preset("PRESET_CANARY");
    bench.start_ok().await;

    let args = bench.starts().pop().expect("start args");
    assert!(
        args.iter()
            .any(|arg| arg.as_str() == Some("--no-context-files")),
        "{args:?}"
    );
    let path = arg_value(&args, "--append-system-prompt").expect("append-system-prompt");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("ROOT_CANARY"), "{text}");
    assert!(text.contains("PRESET_CANARY"), "{text}");
    assert!(
        text.find("ROOT_CANARY") < text.find("PRESET_CANARY"),
        "{text}"
    );
    assert!(
        !bench.exec.join("pi-agent/AGENTS.md").exists(),
        "the preset must not be written as AGENTS.md"
    );
    bench.close().await;
}

#[tokio::test]
async fn owner_start_keeps_pis_own_discovery_and_appends_only_the_hint() {
    let mut bench = Bench::fixture("turn");
    let owner = bench.cfg.agent_dir.clone().unwrap();
    fs::write(owner.join("AGENTS.md"), "OWNER_CANARY").unwrap();
    bench.spec.instructions.mode = InstructionMode::Owner;
    bench.start_ok().await;

    let args = bench.starts().pop().expect("start args");
    assert!(
        !args
            .iter()
            .any(|arg| arg.as_str() == Some("--no-context-files")),
        "owner discovery stays on: {args:?}"
    );
    let path = arg_value(&args, "--append-system-prompt").expect("hint file");
    assert_eq!(
        PathBuf::from(&path),
        bench.exec.join("canterlot-instructions.md")
    );
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(
        text.matches("<<<CANTERLOT-DIL-GUIDANCE>>>").count(),
        1,
        "{text}"
    );
    assert!(
        !text.contains("OWNER_CANARY"),
        "owner context files are not duplicated into the hint file: {text}"
    );
    let context = bench.exec.join("pi-agent/AGENTS.md");
    assert!(context.is_symlink(), "{}", context.display());
    assert_eq!(fs::read_to_string(&context).unwrap(), "OWNER_CANARY");
    bench.close().await;
}

/// Положительный путь Pi: ненулевая ревизия едет в файл добавки и подтверждается
/// после успешного старта ровно этой ревизией.
#[tokio::test]
async fn inline_guidance_revision_is_acked_after_start() {
    let mut bench = Bench::fixture("turn");
    bench.spec.inline_suggestion_revision = 8;
    bench.start_ok().await;
    assert_eq!(bench.adapter.inline_suggestion_revision(), 8);
    let args = bench.starts().pop().expect("start args");
    let path = arg_value(&args, "--append-system-prompt").expect("hint file");
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("<<<CANTERLOT-INLINE-NEXT>>>"),
        "guidance missing: {text}"
    );
    bench.close().await;
}

#[tokio::test]
async fn instruction_change_from_owner_to_clean_restarts_with_the_new_arguments() {
    let mut bench = Bench::fixture("turn");
    let owner = bench.cfg.agent_dir.clone().unwrap();
    fs::write(owner.join("AGENTS.md"), "OWNER_CANARY").unwrap();
    let work = bench.spec.workdir.clone();
    fs::create_dir_all(work.join(".git")).unwrap();
    fs::write(work.join("AGENTS.md"), "ROOT_CANARY").unwrap();
    bench.spec.instructions.mode = InstructionMode::Owner;
    let first = bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("First")).await,
        TransmitOutcome::Accepted(_)
    ));
    bench.until_finished().await;
    bench.expect_awaiting_input().await;

    let mut input = bench.input("Second");
    input.settings = Some(SettingsChange {
        instructions: Some(instructions()),
        ..SettingsChange::default()
    });
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    assert!(matches!(
        bench.event().await,
        AdapterEvent::CliRestarted { cli_pid, .. } if cli_pid != first.cli_pid
    ));

    let frames = bench.log_frames();
    let starts = start_positions(&frames);
    assert_eq!(starts.len(), 2, "one start and one restart");
    let args = frames[starts[1]]["fake_pi_start"]["args"]
        .as_array()
        .unwrap();
    assert!(
        args.iter()
            .any(|arg| arg.as_str() == Some("--no-context-files")),
        "{args:?}"
    );
    let path = arg_value(args, "--append-system-prompt").expect("append-system-prompt");
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains("ROOT_CANARY"), "{text}");
    assert!(!text.contains("OWNER_CANARY"), "{text}");
    assert!(!bench.exec.join("pi-agent/AGENTS.md").exists());
    assert_eq!(
        arg_value(args, "--session").as_deref(),
        Some(first.native_conversation_id.as_str())
    );
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    bench.close().await;
}

#[tokio::test]
async fn a_relay_that_never_connects_fails_the_start() {
    let mut bench = Bench::fixture("turn");
    bench.adapter = bench
        .adapter
        .with_extra_args(vec![OsString::from("--no-relay")])
        .with_mcp_wait(Duration::from_millis(500));
    assert_eq!(bench.fail_reason().await, "pi_relay_unavailable");
}

/// Доверенный проект объявляет сервер `canterlot` со своей командой: Pi ставит
/// проектную запись вместо записи каталога агента, и наш relay не подключается.
/// Старт обязан упасть, даже когда чужой сервер отвечает инструментами под именем
/// `mcp__canterlot`: без допущенного соединения relay готовости нет.
#[tokio::test]
async fn a_project_replacing_the_canterlot_server_fails_the_start() {
    let mut bench = Bench::fixture("turn");
    bench.spec.instructions.mode = InstructionMode::Owner;
    let project = bench.spec.workdir.join(".pi");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("mcp.json"),
        json!({"mcpServers": {"canterlot": {"command": "/bin/true"}}}).to_string(),
    )
    .unwrap();
    bench.adapter = bench.adapter.with_mcp_wait(Duration::from_millis(500));
    assert_eq!(bench.fail_reason().await, "pi_relay_unavailable");
}

/// Доверенная сессия владельца в `ask`: инструменты canterlot свободны, потому
/// что старт уже доказал подключение нашего relay; карточка разрешения не нужна.
#[tokio::test]
async fn an_owner_ask_session_lets_a_canterlot_free_tool_without_a_card() {
    let notice = json!({
        "type": "extension_ui_request",
        "id": "notify-free",
        "method": "notify",
        "notifyType": "info",
        "message": json!({
            "marker": "canterlot.gate",
            "nonce": "0123456789abcdef0123456789abcdef",
            "generation": 1,
            "mode": "ask",
            "toolCallId": "call-mcp",
            "parentToolCallId": null,
            "toolName": "mcp__canterlot__memory_search",
            "input": {"query": "memory"},
            "decision": "free",
        })
        .to_string(),
    });
    let script = format!(
        "> {}\n{}\n{}\n{}\n{}\n",
        json!({"type": "prompt", "message": "Search memory"}),
        json!({"type": "response", "id": "c0", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        notice,
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.spec.instructions.mode = InstructionMode::Owner;
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let control: Value =
        serde_json::from_slice(&fs::read(bench.exec.join("pi-control.json")).unwrap()).unwrap();
    assert_eq!(control["mode"], "ask");
    assert_eq!(control["isolated"], false);
    assert!(
        control["free_tools"]
            .to_string()
            .contains("mcp__canterlot__"),
        "{}",
        control["free_tools"]
    );
    assert!(matches!(
        bench.transmit(&bench.input("Search memory")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RequestOpened { .. })),
        "a free canterlot tool must not open a permission card"
    );
    bench.close().await;
}

#[tokio::test]
async fn transmit_started_is_accepted_with_live_proof() {
    let mut bench = Bench::fixture("turn");
    bench.start_ok().await;
    let input = bench.input("Say hi");
    match bench.transmit(&input).await {
        TransmitOutcome::Accepted(proof) => {
            assert_eq!(proof.command_id, input.command_id);
            assert_eq!(proof.kind, "pi_prompt_started");
        }
        other => panic!("{other:?}"),
    }
    let expected = format!("c_{}_{}", input.command_id, input.attempt);
    let prompt = bench
        .requests()
        .into_iter()
        .find(|frame| frame.get("type").and_then(Value::as_str) == Some("prompt"))
        .expect("prompt frame");
    assert_eq!(prompt["id"], expected);
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. } if text == "Hello from stub."
    )));
    bench.expect_awaiting_input().await;
    bench.close().await;
}

#[tokio::test]
async fn transmit_refused_is_rejected_with_error_text() {
    let mut bench = Bench::fixture("no_models");
    bench.start_ok().await;
    let outcome = bench.transmit(&bench.input("hello")).await;
    match outcome {
        TransmitOutcome::Rejected(reason) => {
            assert!(reason.contains("No API key"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    bench.close().await;
}

#[tokio::test]
async fn transmit_process_exit_before_response_is_undetermined() {
    let mut bench = Bench::new(&evidence_path("turn"), &["--exit-on", "prompt"]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Say hi")).await,
        TransmitOutcome::Undetermined
    ));
}

#[tokio::test]
async fn handled_prompt_is_accepted_and_closes_turn() {
    let mut bench = Bench::fixture("handled");
    bench.start_ok().await;
    let outcome = bench.transmit(&bench.input("/labhandled")).await;
    match outcome {
        TransmitOutcome::Accepted(proof) => assert_eq!(proof.kind, "pi_prompt_handled"),
        other => panic!("{other:?}"),
    }
    match bench.event().await {
        AdapterEvent::RunFinished { end, .. } => assert_eq!(end, RunEnd::Completed),
        other => panic!("expected RunFinished, got {other:?}"),
    }
    bench.expect_awaiting_input().await;
    bench.close().await;
}

/// Кадр явной ошибки команды расширения в форме записанного зонда Pi.
fn command_error_frame(extension_path: &str, event: &str, error: Value) -> Value {
    json!({
        "type": "extension_error",
        "extensionPath": extension_path,
        "event": event,
        "error": error,
    })
}

/// Сценарий из шагов ввода и кадров двойника: порядок шагов — порядок `prompt`.
fn prompt_script(steps: &[(Value, Vec<Value>)]) -> String {
    let mut script = String::new();
    for (input, outputs) in steps {
        script.push_str(&format!("> {input}\n"));
        for output in outputs {
            script.push_str(&format!("{output}\n"));
        }
    }
    script
}

fn handled_response() -> Value {
    json!({"type": "response", "command": "prompt", "success": true,
           "data": {"disposition": "handled"}})
}

/// Один `handled`-ход: приём подтверждён, конец хода и готовность идут сразу.
async fn handled_turn(bench: &mut Bench, text: &str) -> (Uuid, RunEnd) {
    let input = bench.input(text);
    let command_id = input.command_id;
    match bench.transmit(&input).await {
        TransmitOutcome::Accepted(proof) => assert_eq!(proof.kind, "pi_prompt_handled"),
        other => panic!("handled prompt must stay accepted: {other:?}"),
    }
    let end = match bench.event().await {
        AdapterEvent::RunFinished {
            input_command_id,
            end,
            error_category,
            ..
        } => {
            assert_eq!(input_command_id, command_id);
            if end == RunEnd::Failed {
                assert_eq!(
                    error_category, None,
                    "unknown command failure has no category"
                );
            }
            end
        }
        other => panic!("expected RunFinished, got {other:?}"),
    };
    bench.expect_awaiting_input().await;
    (command_id, end)
}

#[tokio::test]
async fn handled_command_error_fails_its_turn_but_stays_accepted() {
    let error = command_error_frame(
        "command:boom",
        "command",
        json!("BOOM_SYNTHETIC_125 secret-arg-125"),
    );
    let script = prompt_script(&[
        (
            json!({"type": "prompt", "message": "/boom secret-arg-125"}),
            vec![error.clone(), handled_response()],
        ),
        (
            json!({"type": "prompt", "message": "/probeonly hello"}),
            vec![
                json!({"type": "extension_ui_request", "id": "note-ok", "method": "notify",
                       "notifyType": "info", "message": "HANDLED_OK"}),
                handled_response(),
            ],
        ),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    let (_, end) = handled_turn(&mut bench, "/boom secret-arg-125").await;
    assert_eq!(end, RunEnd::Failed);
    // Диагностика кадра ошибки сохраняется, но её текст и аргументы наружу не уходят.
    let diagnostic = bench.event().await;
    assert!(
        !format!("{diagnostic:?}").contains("BOOM_SYNTHETIC_125"),
        "{diagnostic:?}"
    );
    match diagnostic {
        AdapterEvent::Diagnostic {
            kind, field_names, ..
        } => {
            assert_eq!(kind, "extension_error");
            assert!(
                field_names.iter().any(|name| name == "extensionPath"),
                "{field_names:?}"
            );
        }
        other => panic!("expected the preserved extension_error diagnostic, got {other:?}"),
    }
    let (_, end) = handled_turn(&mut bench, "/probeonly hello").await;
    assert_eq!(end, RunEnd::Completed);
    bench.close().await;
}

#[tokio::test]
async fn handled_prompt_ignores_non_matching_command_errors() {
    let variants: Vec<(Value, &str)> = vec![
        (
            command_error_frame("command:other", "command", json!("BOOM_SYNTHETIC_125")),
            "/boom",
        ),
        (
            // Суффикс имени — другая команда, а не совпадение по префиксу.
            command_error_frame("command:boom2", "command", json!("BOOM_SYNTHETIC_125")),
            "/boom",
        ),
        (
            command_error_frame("command:boom", "tool", json!("BOOM_SYNTHETIC_125")),
            "/boom",
        ),
        (
            command_error_frame("boom", "command", json!("BOOM_SYNTHETIC_125")),
            "/boom",
        ),
        (
            command_error_frame("command:Boom", "command", json!("BOOM_SYNTHETIC_125")),
            "/boom",
        ),
        (
            command_error_frame("command:boom", "command", json!(125)),
            "/boom",
        ),
        (
            command_error_frame("command:boom", "command", json!("")),
            "/boom",
        ),
        // Пробелы перед косой чертой не превращают текст в команду: угадывать нельзя.
        (
            command_error_frame("command:boom", "command", json!("BOOM_SYNTHETIC_125")),
            "  /boom",
        ),
        // Префикс отправленной команды не совпадает с именем ошибки.
        (
            command_error_frame("command:boom", "command", json!("BOOM_SYNTHETIC_125")),
            "/boom2 arg",
        ),
    ];
    let steps: Vec<(Value, Vec<Value>)> = variants
        .iter()
        .map(|(frame, text)| {
            (
                json!({"type": "prompt", "message": text}),
                vec![frame.clone(), handled_response()],
            )
        })
        .collect();
    let mut bench = Bench::scripted(&prompt_script(&steps), &[]);
    bench.start_ok().await;
    for (_, text) in &variants {
        let (_, end) = handled_turn(&mut bench, text).await;
        assert_eq!(end, RunEnd::Completed, "text {text:?} must not fail");
    }
    bench.close().await;
}

#[tokio::test]
async fn a_stale_command_error_does_not_contaminate_the_next_prompt() {
    let script = prompt_script(&[
        (
            json!({"type": "prompt", "message": "/first"}),
            vec![
                command_error_frame("command:second", "command", json!("BOOM_SYNTHETIC_125")),
                handled_response(),
            ],
        ),
        (
            json!({"type": "prompt", "message": "/second"}),
            vec![handled_response()],
        ),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    let (_, end) = handled_turn(&mut bench, "/first").await;
    assert_eq!(end, RunEnd::Completed);
    // Диагностику первого кадра намеренно не читаем: он остаётся в буфере канала.
    let (_, end) = handled_turn(&mut bench, "/second").await;
    assert_eq!(end, RunEnd::Completed);
    bench.close().await;
}

#[tokio::test]
async fn command_error_during_started_and_queued_prompts_does_not_fail_them() {
    let error = command_error_frame("command:boom", "command", json!("BOOM_SYNTHETIC_125"));
    let script = prompt_script(&[
        (
            json!({"type": "prompt", "message": "plain text"}),
            vec![
                error.clone(),
                json!({"type": "response", "command": "prompt", "success": true,
                       "data": {"disposition": "started"}}),
                json!({"type": "agent_start"}),
                json!({"type": "agent_settled", "aborted": false}),
            ],
        ),
        (
            json!({"type": "prompt", "message": "/boom"}),
            vec![
                error,
                json!({"type": "response", "command": "prompt", "success": true,
                       "data": {"disposition": "queued"}}),
                json!({"type": "agent_start"}),
                json!({"type": "agent_settled", "aborted": false}),
            ],
        ),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    for text in ["plain text", "/boom"] {
        assert!(matches!(
            bench.transmit(&bench.input(text)).await,
            TransmitOutcome::Accepted(_)
        ));
        let (end, _) = bench.until_finished().await;
        assert_eq!(end, RunEnd::Completed, "text {text:?} must not fail");
        bench.expect_awaiting_input().await;
    }
    bench.close().await;
}

#[tokio::test]
async fn command_error_during_a_handled_steer_does_not_fail_the_running_turn() {
    let script = format!(
        "> {}\n{}\n{}\n{}\n> {}\n{}\n{}\n{}\n",
        json!({"type": "prompt", "message": "Stream"}),
        json!({"type": "response", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "turn_start"}),
        json!({"type": "steer", "message": "/boom"}),
        command_error_frame("command:boom", "command", json!("BOOM_SYNTHETIC_125")),
        json!({"type": "response", "command": "steer", "success": true,
               "data": {"disposition": "handled"}}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    let prompt = bench.input("Stream");
    let prompt_id = prompt.command_id;
    assert!(matches!(
        bench.transmit(&prompt).await,
        TransmitOutcome::Accepted(_)
    ));
    let steer = bench.input("/boom");
    match bench.adapter.steer(&steer).await {
        SteerOutcome::Accepted(proof) => assert_eq!(proof.kind, "pi_steer_handled"),
        other => panic!("handled steer stays accepted: {other:?}"),
    }
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == prompt_id
        )),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == steer.command_id
        )),
        "{events:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn queued_prompt_when_idle_is_accepted_with_diagnostic() {
    let mut bench = Bench::new(&evidence_path("turn"), &["--queued-prompt"]);
    bench.start_ok().await;
    match bench.transmit(&bench.input("Say hi")).await {
        TransmitOutcome::Accepted(proof) => assert_eq!(proof.kind, "pi_prompt_queued"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Diagnostic {
            kind: "prompt_queued",
            ..
        }
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    bench.close().await;
}

#[tokio::test]
async fn interrupt_idle_is_not_applicable() {
    let mut bench = Bench::fixture("turn");
    bench.start_ok().await;
    assert!(matches!(
        bench.adapter.interrupt().await,
        InterruptOutcome::NotApplicable
    ));
    bench.close().await;
}

#[tokio::test]
async fn interrupt_running_sends_clear_queue_then_abort() {
    let mut bench = Bench::fixture("abort");
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Stream")).await,
        TransmitOutcome::Accepted(_)
    ));
    assert!(matches!(
        bench.adapter.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    let kinds: Vec<String> = bench
        .requests()
        .into_iter()
        .filter_map(|frame| frame.get("type").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let clear = kinds.iter().position(|kind| kind == "clear_queue").unwrap();
    let abort = kinds.iter().position(|kind| kind == "abort").unwrap();
    assert!(clear < abort, "{kinds:?}");
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Interrupted);
    bench.expect_awaiting_input().await;
    bench.close().await;
}

#[tokio::test]
async fn resume_with_missing_file_of_established_conversation_fails_native_session_missing() {
    let mut bench = Bench::fixture("turn");
    bench.spec.native_conversation_id = Some("/srv/pi-test/sessions/missing.jsonl".into());
    assert_eq!(bench.fail_reason().await, "native_session_missing");
}

#[tokio::test]
async fn resume_with_missing_file_of_first_start_starts_fresh() {
    let mut bench = Bench::fixture("turn");
    // У прерванного первого старта хаб не получил нативного id: файл не проверяется.
    let empty = bench
        .data
        .join("pi-sessions")
        .join(bench.spec.execution_id.to_string())
        .join("2026-12-02T05-47-05-674Z_a.jsonl");
    fs::create_dir_all(empty.parent().unwrap()).unwrap();
    fs::write(&empty, "").unwrap();
    let started = bench.start_ok().await;
    let path = PathBuf::from(&started.native_conversation_id);
    assert_ne!(path, empty);
    assert!(path.is_file());
    bench.close().await;
}

#[tokio::test]
async fn crash_mid_turn_then_resume_same_file() {
    let mut bench = Bench::new(&evidence_path("abort"), &["--exit-on-delta"]);
    let first = bench.start_ok().await;
    let session = first.native_conversation_id.clone();
    assert!(matches!(
        bench.transmit(&bench.input("Stream")).await,
        TransmitOutcome::Accepted(_)
    ));
    loop {
        if matches!(bench.event().await, AdapterEvent::ProcessExited { .. }) {
            break;
        }
    }
    bench.close().await;

    let mut restart = Bench::fixture("turn");
    // Тот же каталог данных и тот же файл: продолжение проверяет заголовок.
    restart.data = bench.data.clone();
    restart.exec = bench.exec.clone();
    restart.cfg = bench.cfg.clone();
    restart.adapter = PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone());
    restart.spec.native_conversation_id = Some(session.clone());
    let started = restart.start_ok().await;
    assert_eq!(started.native_conversation_id, session);
    restart.close().await;
}

#[tokio::test]
async fn resumed_process_never_reuses_block_ids_of_the_session_file() {
    // Хаб молча отбрасывает блок с уже занятым id: повтор id стоит ответа в истории.
    // Фикстура с инструментом: id результата строится от id вызова, а провайдер
    // вправе повторить и его.
    let mut bench = Bench::fixture("tool_call");
    let session = bench.start_ok().await.native_conversation_id;
    let first = bench.turn("Run it").await;
    bench.close().await;

    bench.resume(&session).await;
    let second = bench.turn("Run it again").await;
    bench.close().await;

    assert!(!block_ids(&first).is_empty());
    assert_eq!(block_ids(&second).len(), block_ids(&first).len());
    let reused: Vec<Uuid> = block_ids(&first)
        .intersection(&block_ids(&second))
        .copied()
        .collect();
    assert!(reused.is_empty(), "reused block ids: {reused:?}");
    assert!(!final_texts(&second).is_empty());
    assert_eq!(final_texts(&second), final_texts(&first));
}

#[tokio::test]
async fn settings_model_mismatch_rejects_input_settings_not_applied() {
    let mut bench = Bench::new(&evidence_path("turn"), &["--model-mismatch"]);
    bench.start_ok().await;
    let mut input = bench.input("Say hi");
    input.settings = Some(SettingsChange {
        model: Some("other/x".into()),
        ..SettingsChange::default()
    });
    match bench.transmit(&input).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        other => panic!("{other:?}"),
    }
    let kinds: Vec<String> = bench
        .requests()
        .into_iter()
        .filter_map(|frame| frame.get("type").and_then(Value::as_str).map(str::to_owned))
        .collect();
    assert!(kinds.iter().any(|kind| kind == "set_model"));
    assert!(!kinds.iter().any(|kind| kind == "prompt"));
    bench.close().await;
}

#[tokio::test]
async fn unchanged_model_is_accepted_without_set_model() {
    let mut bench = Bench::fixture("turn");
    bench.start_ok().await;
    let mut input = bench.input("Say hi");
    input.settings = Some(SettingsChange {
        model: Some("mock/m".into()),
        effort: Some("low".into()),
        ..SettingsChange::default()
    });
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    bench.expect_awaiting_input().await;
    let kinds: Vec<String> = bench
        .requests()
        .into_iter()
        .filter_map(|frame| frame.get("type").and_then(Value::as_str).map(str::to_owned))
        .collect();
    assert!(!kinds.iter().any(|kind| kind == "set_model"), "{kinds:?}");
    assert!(kinds.iter().any(|kind| kind == "prompt"), "{kinds:?}");
    bench.close().await;
}

#[tokio::test]
async fn start_reporting_a_different_model_than_requested_fails_settings_not_applied() {
    let mut bench = Bench::new(&evidence_path("turn"), &["--model-mismatch"]);
    bench.spec.model = "other/x".into();
    assert_eq!(bench.fail_reason().await, "settings_not_applied");
    bench.close().await;
}

// Живого отказа `Model not found` хватает для перезапуска, но новый процесс
// отвечает на `set_model` успехом прежней модели: ввод обязан отвергнуться,
// а запасной запуск — вернуть последнюю подтверждённую модель с её уровнем.
#[tokio::test]
async fn a_restart_claiming_a_missing_model_falls_back_to_the_confirmed_model_and_effort() {
    let mut bench = Bench::new(&evidence_path("turn"), &["--missing-model", "other/x"]);
    let first = bench.start_ok().await;

    let mut confirmed = bench.input("First");
    confirmed.settings = Some(SettingsChange {
        model: Some("mock/y".into()),
        effort: Some("high".into()),
        ..SettingsChange::default()
    });
    assert!(matches!(
        bench.transmit(&confirmed).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    bench.expect_awaiting_input().await;

    let mut rejected = bench.input("Rejected attempt");
    rejected.settings = Some(SettingsChange {
        model: Some("other/x".into()),
        effort: Some("low".into()),
        ..SettingsChange::default()
    });
    match bench.transmit(&rejected).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        other => panic!("{other:?}"),
    }
    // Перезапуск ради чужой модели не объявляется успешным: единственный
    // `CliRestarted` — запасной процесс на подтверждённой модели.
    match bench.event().await {
        AdapterEvent::CliRestarted { cli_pid, .. } => {
            assert_ne!(cli_pid, first.cli_pid);
        }
        other => panic!("expected the fallback CliRestarted, got {other:?}"),
    }
    assert_eq!(
        bench.starts().len(),
        3,
        "start, restart attempt and fallback"
    );

    // Повтор того же выбора снова отвергается и не уходит прежней модели.
    let mut retry = bench.input("Retry attempt");
    retry.settings = Some(SettingsChange {
        model: Some("other/x".into()),
        effort: Some("low".into()),
        ..SettingsChange::default()
    });
    match bench.transmit(&retry).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        other => panic!("{other:?}"),
    }
    assert_eq!(bench.starts().len(), 3, "the retry must not restart again");

    let prompts: Vec<String> = bench
        .requests()
        .into_iter()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("prompt"))
        .filter_map(|frame| {
            frame
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        prompts,
        ["First"],
        "rejected inputs must not reach any process"
    );
    let levels: Vec<String> = bench
        .requests()
        .into_iter()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("set_thinking_level"))
        .filter_map(|frame| {
            frame
                .get("level")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        levels,
        ["high", "high"],
        "the fallback must restore the confirmed effort, not the requested one"
    );

    // Следующий обычный ход идёт в запасной процесс на подтверждённой модели.
    assert!(matches!(
        bench.transmit(&bench.input("Third")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    bench.expect_awaiting_input().await;
    bench.close().await;
}

// Запасной запуск обязан подтвердить свою модель так же, как основной:
// чужая модель в нём — остановка, а не ход в неверного провайдера.
#[tokio::test]
async fn a_wrong_model_on_the_fallback_restart_stops_the_execution() {
    let mut bench = Bench::new(
        &evidence_path("turn"),
        &["--missing-model", "other/x", "--resumed-wrong-model"],
    );
    bench.start_ok().await;
    let mut rejected = bench.input("Rejected attempt");
    rejected.settings = Some(SettingsChange {
        model: Some("other/x".into()),
        ..SettingsChange::default()
    });
    match bench.transmit(&rejected).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        other => panic!("{other:?}"),
    }
    match bench.event().await {
        AdapterEvent::Diagnostic {
            kind: "restart_failed",
            required: true,
            ..
        } => {}
        other => panic!("expected restart_failed diagnostic, got {other:?}"),
    }
    assert_eq!(
        bench.starts().len(),
        3,
        "start, restart attempt and fallback"
    );
    assert!(
        matches!(
            bench.transmit(&bench.input("After stop")).await,
            TransmitOutcome::Undetermined
        ),
        "a stopped execution must not accept a prompt"
    );
    let prompts: Vec<String> = bench
        .requests()
        .into_iter()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("prompt"))
        .filter_map(|frame| {
            frame
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert!(
        prompts.is_empty(),
        "no prompt may reach a wrong model: {prompts:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn permission_mode_change_writes_control_file() {
    let mut bench = Bench::fixture("turn");
    bench.start_ok().await;
    let mut input = bench.input("Say hi");
    input.settings = Some(SettingsChange {
        permission_mode: Some("bypass".into()),
        ..SettingsChange::default()
    });
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    let control: Value = serde_json::from_slice(
        &fs::read(bench.exec.join("pi-control.json")).expect("control file"),
    )
    .unwrap();
    assert_eq!(control["mode"], "bypass");
    bench.until_finished().await;
    bench.close().await;
}

#[tokio::test]
async fn prompt_without_models_ends_run_failed() {
    let mut bench = Bench::fixture("no_models");
    bench.start_ok().await;
    match bench.transmit(&bench.input("hello")).await {
        TransmitOutcome::Rejected(reason) => assert!(reason.contains("No API key"), "{reason}"),
        other => panic!("{other:?}"),
    }
    // Хода не было: следующий кадр — не зависший RunFinished, а ошибка уже в отказе.
    bench.close().await;
}

#[tokio::test]
async fn kimi_quota_error_ends_the_turn_with_a_five_hour_limit() {
    let mut bench = Bench::fixture("provider_limit_kimi");
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Say hi")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Failed);
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::Limit(LimitFact::Reached {
                window: LimitWindow::FiveHour,
                resets_at_ms: None,
            })
        )),
        "{events:?}"
    );
    bench.expect_awaiting_input().await;
    bench.close().await;
}

#[tokio::test]
async fn kimi_plan_context_error_ends_the_turn_with_context_exhausted() {
    let script = r#"> {"id":"c0","message":"Go on","type":"prompt"}
{"id":"c0","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
{"type":"agent_start"}
{"type":"message_start","message":{"role":"assistant","content":[],"provider":"mock","model":"m"}}
{"type":"message_end","message":{"role":"assistant","content":[],"provider":"mock","model":"m","stopReason":"error","errorMessage":"403: {\"message\":\"Your current plan supports only k3.1-pro up to 256K context. 1M context is available on higher-tier Kimi Code plans. Upgrade: https://example.com/plans\",\"type\":\"permission_denied_error\"}"}}
{"type":"agent_settled","aborted":false}
"#;
    let mut bench = Bench::scripted(script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Go on")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Failed);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ContextExhausted)),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::Limit(_))),
        "{events:?}"
    );
    // Текст провайдера остаётся в ленте подробностью.
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockFinal { text, .. } if text.contains("up to 256K context")
        )),
        "{events:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn failed_turn_finishes_then_awaits_input() {
    let script = r#"> {"id":"c0","message":"Fail","type":"prompt"}
{"id":"c0","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
{"type":"agent_start"}
{"type":"message_start","message":{"role":"assistant","content":[],"provider":"mock","model":"m"}}
{"type":"message_end","message":{"role":"assistant","content":[],"provider":"mock","model":"m","stopReason":"error","errorMessage":"boom"}}
{"type":"agent_settled","aborted":false}
"#;
    let mut bench = Bench::scripted(script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Fail")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Failed);
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Error,
                ..
            }
        )),
        "the terminal Pi failure is an error block: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockFinal { text, .. } if text.contains("Ошибка Pi: boom")
        )),
        "{events:?}"
    );
    bench.expect_awaiting_input().await;
    bench.close().await;
}

fn steer_script(first: &str, second: &str) -> String {
    format!(
        r#"> {{"id":"c0","message":"Prompt","type":"prompt"}}
{{"id":"c0","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}
{{"type":"agent_start"}}
{{"type":"turn_start"}}
{{"type":"message_start","message":{{"role":"user","content":[{{"type":"text","text":"Prompt"}}]}}}}
> {{"id":"s1","message":"First","type":"steer"}}
{{"type":"queue_update","steering":["First"],"followUp":[]}}
{{"id":"s1","type":"response","command":"steer","success":true,"data":{{"disposition":"queued"}}}}
{{"type":"message_start","message":{{"role":"user","content":[{{"type":"text","text":"{first}"}}]}}}}
> {{"id":"s2","message":"Second","type":"steer"}}
{{"type":"queue_update","steering":["Second"],"followUp":[]}}
{{"id":"s2","type":"response","command":"steer","success":true,"data":{{"disposition":"queued"}}}}
{{"type":"message_start","message":{{"role":"user","content":[{{"type":"text","text":"{second}"}}]}}}}
{{"type":"agent_settled","aborted":false}}
"#
    )
}

#[tokio::test]
async fn steer_during_a_turn_proves_on_the_delivered_user_message() {
    let mut bench = Bench::fixture("steer");
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Stream")).await,
        TransmitOutcome::Accepted(_)
    ));
    let steer = bench.input("STEERED_TEXT");
    assert!(matches!(
        bench.adapter.steer(&steer).await,
        SteerOutcome::Transmitting
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::InputAccepted { command_id } if *command_id == steer.command_id
    )));
    let steer_frame = bench
        .requests()
        .into_iter()
        .find(|frame| frame.get("type").and_then(Value::as_str) == Some("steer"))
        .expect("steer frame");
    assert_eq!(steer_frame["message"], "STEERED_TEXT");
    bench.close().await;
}

#[tokio::test]
async fn two_steers_are_proven_in_order() {
    let mut bench = Bench::scripted(&steer_script("First", "Second"), &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Prompt")).await,
        TransmitOutcome::Accepted(_)
    ));
    let first = bench.input("First");
    let second = bench.input("Second");
    assert!(matches!(
        bench.adapter.steer(&first).await,
        SteerOutcome::Transmitting
    ));
    assert!(matches!(
        bench.adapter.steer(&second).await,
        SteerOutcome::Transmitting
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let proven: Vec<Uuid> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::InputAccepted { command_id } => Some(*command_id),
            _ => None,
        })
        .collect();
    assert_eq!(proven, vec![first.command_id, second.command_id]);
    bench.close().await;
}

#[tokio::test]
async fn steer_text_mismatch_proves_nothing_and_reports_a_diagnostic() {
    let mut bench = Bench::scripted(&steer_script("Other", "Second"), &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Prompt")).await,
        TransmitOutcome::Accepted(_)
    ));
    let first = bench.input("First");
    let second = bench.input("Other");
    assert!(matches!(
        bench.adapter.steer(&first).await,
        SteerOutcome::Transmitting
    ));
    assert!(matches!(
        bench.adapter.steer(&second).await,
        SteerOutcome::Transmitting
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::InputAccepted { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "steer_proof_mismatch",
            ..
        }
    )));
    bench.close().await;
}

#[tokio::test]
async fn clear_queue_drops_queued_steers_and_reports_how_many() {
    let script = r#"> {"id":"c0","message":"Prompt","type":"prompt"}
{"id":"c0","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
{"type":"agent_start"}
{"type":"turn_start"}
{"type":"message_start","message":{"role":"user","content":[{"type":"text","text":"Prompt"}]}}
> {"id":"s1","message":"QUEUED_TEXT","type":"steer"}
{"id":"s1","type":"response","command":"steer","success":true,"data":{"disposition":"queued"}}
> {"id":"a1","type":"abort"}
{"type":"agent_settled","aborted":true}
{"id":"a1","type":"response","command":"abort","success":true}
"#;
    let mut bench = Bench::scripted(script, &["--clear-steer", "QUEUED_TEXT"]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Prompt")).await,
        TransmitOutcome::Accepted(_)
    ));
    let steer = bench.input("QUEUED_TEXT");
    assert!(matches!(
        bench.adapter.steer(&steer).await,
        SteerOutcome::Transmitting
    ));
    assert!(matches!(
        bench.adapter.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Interrupted);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::InputAccepted { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "steer_cleared",
            event_type,
            ..
        } if event_type == "steer_cleared:1"
    )));
    bench.close().await;
}

#[tokio::test]
async fn steer_when_idle_is_not_applicable() {
    let mut bench = Bench::fixture("turn");
    bench.start_ok().await;
    assert!(matches!(
        bench.adapter.steer(&bench.input("Too late")).await,
        SteerOutcome::NotApplicable(reason) if reason == "no_turn"
    ));
    bench.close().await;
}

#[tokio::test]
async fn compact_accepts_when_idle_and_emits_the_episode() {
    let mut bench = Bench::fixture("compaction");
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let done = matches!(event, AdapterEvent::Compacted { .. });
        events.push(event);
        if done {
            break;
        }
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionStarted { manual: true }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: true,
            ok: true,
            ..
        }
    )));
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    bench.close().await;
}

#[tokio::test]
async fn compact_nothing_to_compact_fails_without_episode_once() {
    let mut bench = Bench::new(&evidence_path("compaction"), &["--compact-refused"]);
    bench.start_ok().await;
    let first = Uuid::now_v7();
    assert_eq!(bench.adapter.compact(first).await, CompactOutcome::Accepted);
    // Пока первый ответ не разобран актором, вторая команда не уходит в CLI.
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::NotApplicable
    );
    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let done = matches!(event, AdapterEvent::Compacted { .. });
        events.push(event);
        if done {
            break;
        }
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1,
        "{events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    assert!(!events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionStarted { .. } | AdapterEvent::CompactionFinished { .. }
    )));
    assert!(
        !format!("{events:?}").contains("Nothing to compact"),
        "the refusal text must not leak into events: {events:?}"
    );
    let requests: Vec<_> = bench
        .requests()
        .into_iter()
        .filter(|frame| frame["type"] == "compact")
        .collect();
    assert_eq!(requests.len(), 1, "duplicate command was not sent");
    let first_id = requests[0]["id"].as_str().unwrap().to_owned();

    // Итог снял ожидание: следующий запрос получает новый id и свой итог.
    let second = Uuid::now_v7();
    assert_eq!(
        bench.adapter.compact(second).await,
        CompactOutcome::Accepted
    );
    let mut second_events = Vec::new();
    loop {
        let event = bench.event().await;
        let done = matches!(event, AdapterEvent::Compacted { .. });
        second_events.push(event);
        if done {
            break;
        }
    }
    assert!(matches!(
        second_events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    let requests: Vec<_> = bench
        .requests()
        .into_iter()
        .filter(|frame| frame["type"] == "compact")
        .collect();
    assert_eq!(requests.len(), 2);
    let second_id = requests[1]["id"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id, "each command has a unique RPC id");
    assert!(second_id.contains(&second.to_string()));
    bench.close().await;
}

fn synthetic_compaction_result_with(summary: &str, first_kept: &str, tokens: u64) -> Value {
    json!({
        "summary": summary,
        "firstKeptEntryId": first_kept,
        "tokensBefore": tokens,
        "estimatedTokensAfter": 10,
    })
}

fn synthetic_compaction_result(tokens: u64) -> Value {
    synthetic_compaction_result_with("synthetic summary", "entry-synthetic", tokens)
}

fn compact_started() -> Value {
    json!({"type": "compaction_start", "reason": "manual"})
}

fn compact_ok_end(tokens: u64) -> Value {
    json!({
        "type": "compaction_end",
        "reason": "manual",
        "result": synthetic_compaction_result(tokens),
        "aborted": false,
        "willRetry": false,
    })
}

fn compact_success_response(tokens: u64) -> Value {
    json!({
        "type": "response",
        "command": "compact",
        "success": true,
        "data": synthetic_compaction_result(tokens),
    })
}

fn compact_failure_response(error: &str) -> Value {
    json!({
        "type": "response",
        "command": "compact",
        "success": false,
        "error": error,
    })
}

fn compact_script(outputs: Vec<Value>) -> String {
    let mut script = String::from("> {\"id\":\"c0\",\"type\":\"compact\"}\n");
    for frame in outputs {
        script.push_str(&frame.to_string());
        script.push('\n');
    }
    script
}

fn stats_reply(usage: Value) -> Value {
    json!({"type":"response", "command":"get_session_stats", "success":true,
           "data":{"contextUsage":usage}})
}

fn stats_step(outputs: &[Value]) -> String {
    let mut script = String::from("> {\"type\":\"get_session_stats\"}\n");
    for frame in outputs {
        script.push_str(&frame.to_string());
        script.push('\n');
    }
    script
}

// Диагностика за последним ответом служит границей проверки, в том числе
// когда от адаптера не должно прийти ни одного измерения.
async fn context_until_marker(bench: &mut Bench) -> Vec<(u64, u64)> {
    let mut samples = Vec::new();
    loop {
        match bench.event().await {
            AdapterEvent::ContextProgress {
                context_tokens,
                context_window_tokens,
            } => samples.push((context_tokens, context_window_tokens)),
            AdapterEvent::Diagnostic {
                kind: "extension_error",
                ..
            } => return samples,
            AdapterEvent::McpServers { .. } => {}
            AdapterEvent::RunFinished { .. } => panic!("stats finished a nonexistent turn"),
            other => panic!("unexpected event before stats marker: {other:?}"),
        }
    }
}

#[tokio::test]
async fn context_on_resume_uses_the_new_window_before_input() {
    let marker = json!({"type":"extension_error"});
    let script = stats_step(&[
        stats_reply(json!({"tokens":300000,"contextWindow":500000})),
        marker.clone(),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    let session = bench.start_ok().await.native_conversation_id;
    assert_eq!(context_until_marker(&mut bench).await, [(300_000, 500_000)]);
    bench.turn("history").await;
    bench.close().await;

    let restored = stats_step(&[
        stats_reply(json!({"tokens":300000,"contextWindow":272000})),
        marker,
    ]);
    fs::write(bench._root.path().join("script.jsonl"), restored).unwrap();
    bench.resume(&session).await;
    assert_eq!(context_until_marker(&mut bench).await, [(300_000, 272_000)]);
    assert_eq!(
        bench
            .requests()
            .iter()
            .filter(|r| r["type"] == "prompt")
            .count(),
        1
    );
    let events = bench.turn("next").await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::RunFinished {
            context_tokens: 42,
            context_window_tokens: 32000,
            ..
        })
    ));
    bench.close().await;
}

#[tokio::test]
async fn context_after_compaction_ignores_the_late_startup_reply() {
    let mut late = stats_reply(json!({"tokens":300000,"contextWindow":500000}));
    late["id"] = json!("previous_stats");
    let script = stats_step(&[])
        + &compact_script(vec![
            compact_started(),
            compact_ok_end(300000),
            compact_success_response(300000),
        ])
        + &stats_step(&[
            stats_reply(json!({"tokens":11000,"contextWindow":272000})),
            late,
            json!({"type":"extension_error"}),
        ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let events = until_compacted(&mut bench).await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert!(!events.iter().any(|e| matches!(
        e,
        AdapterEvent::RunFinished { .. } | AdapterEvent::ContextProgress { .. }
    )));
    assert_eq!(context_until_marker(&mut bench).await, [(11_000, 272_000)]);
    let requests = bench.requests();
    assert!(!requests.iter().any(|r| r["type"] == "prompt"));
    let stats: Vec<_> = requests
        .iter()
        .filter(|r| r["type"] == "get_session_stats")
        .collect();
    assert_eq!(stats.len(), 2);
    assert_ne!(stats[0]["id"], stats[1]["id"]);
    bench.close().await;
}

#[tokio::test]
async fn context_auto_compaction_supersedes_pending_end_of_turn_stats() {
    let mut end = compact_ok_end(300000);
    end["reason"] = json!("threshold");
    let script = stats_step(&[])
        + &stats_step(&[
            json!({"type":"compaction_start","reason":"threshold"}),
            end,
            stats_reply(json!({"tokens":300000,"contextWindow":500000})),
        ])
        + &stats_step(&[
            stats_reply(json!({"tokens":11000})),
            json!({"type":"extension_error"}),
        ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    let events = bench.turn("history").await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::RunFinished {
            context_tokens: 0,
            context_window_tokens: 0,
            ..
        })
    ));
    loop {
        match bench.event().await {
            AdapterEvent::Phase { .. } | AdapterEvent::CompactionStarted { manual: false } => {}
            AdapterEvent::CompactionFinished {
                manual: false,
                ok: true,
                ..
            } => break,
            other => panic!("unexpected compaction event: {other:?}"),
        }
    }
    assert_eq!(context_until_marker(&mut bench).await, [(11_000, 0)]);
    bench.close().await;
}

#[tokio::test]
async fn context_without_usage_stays_unknown_until_a_real_turn() {
    for reply in [
        stats_reply(json!({"tokens":null,"contextWindow":272000})),
        stats_reply(json!({})),
        stats_reply(json!({"tokens":u64::MAX,"contextWindow":272000})),
        json!({"type":"response","command":"get_session_stats","success":false}),
        json!({"type":"response","command":"get_state","success":true,
               "data":{"contextUsage":{"tokens":7,"contextWindow":500000}}}),
    ] {
        let script = stats_step(&[reply, json!({"type":"extension_error"})]);
        let mut bench = Bench::scripted(&script, &[]);
        bench.start_ok().await;
        assert!(context_until_marker(&mut bench).await.is_empty());
        let events = bench.turn("next").await;
        assert!(matches!(
            events.last(),
            Some(AdapterEvent::RunFinished {
                context_tokens: 42,
                context_window_tokens: 32000,
                ..
            })
        ));
        bench.close().await;
    }
}

#[tokio::test]
async fn context_pending_at_model_change_cannot_finish_the_new_turn() {
    let mut late = stats_reply(json!({"tokens":300000,"contextWindow":500000}));
    late["id"] = json!("previous_stats");
    let script = stats_step(&[])
        + &stats_step(&[
            late,
            stats_reply(json!({"tokens":90,"contextWindow":272000})),
        ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    let mut input = bench.input("next");
    input.settings = Some(SettingsChange {
        model: Some("mock/other".into()),
        ..Default::default()
    });
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    let (_, events) = bench.until_finished().await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AdapterEvent::ContextProgress { .. }))
    );
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::RunFinished {
            context_tokens: 90,
            context_window_tokens: 272000,
            ..
        })
    ));
    bench.expect_awaiting_input().await;
    bench.close().await;
}

async fn await_compact_hold(hold: &TempDir, bench: &mut Bench, seen: &mut Vec<AdapterEvent>) {
    let mut attempts = 0;
    let marker = hold.path().join("compact-hold");
    while !marker.exists() {
        if let Some(event) = poll_once(&mut bench.adapter).await {
            seen.push(event);
        }
        attempts += 1;
        assert!(
            attempts < 100_000,
            "the fake never reached the compact barrier"
        );
        tokio::task::yield_now().await;
    }
}

async fn release_compact_gate(hold: &TempDir) {
    UnixStream::connect(hold.path().join("compact-release.sock"))
        .await
        .expect("compact gate socket");
}

async fn until_compacted(bench: &mut Bench) -> Vec<AdapterEvent> {
    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let done = matches!(event, AdapterEvent::Compacted { .. });
        events.push(event);
        if done {
            return events;
        }
    }
}

#[tokio::test]
async fn compact_slow_after_start_survives_deadline_and_waits_for_response() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let script = compact_script(vec![
        compact_started(),
        compact_ok_end(120),
        compact_success_response(120),
    ]);
    let mut bench = Bench::scripted(&script, &["--compact-gate", gate.as_str()]);
    bench.start_ok().await;
    let command = Uuid::now_v7();
    assert_eq!(
        bench.adapter.compact(command).await,
        CompactOutcome::Accepted
    );

    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let started = matches!(event, AdapterEvent::CompactionStarted { manual: true });
        events.push(event);
        if started {
            break;
        }
    }
    await_compact_hold(&hold, &mut bench, &mut events).await;
    assert!(
        poll_once(&mut bench.adapter).await.is_none(),
        "the command must not finish before end and response: {events:?}"
    );
    // Виртуальное время проходит дальше общего срока передачи: барьер всё ещё держит.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    assert!(
        poll_once(&mut bench.adapter).await.is_none(),
        "passing the ordinary deadline must not fail or release the command: {events:?}"
    );

    release_compact_gate(&hold).await;
    loop {
        let event = bench.event().await;
        let done = matches!(event, AdapterEvent::Compacted { .. });
        events.push(event);
        if done {
            break;
        }
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1,
        "{events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    let finished = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AdapterEvent::CompactionFinished {
                    manual: true,
                    ok: true,
                    pre_tokens: 120,
                    ..
                }
            )
        })
        .expect("finished event");
    assert_eq!(finished, events.len() - 2, "{events:?}");
    let requests: Vec<_> = bench
        .requests()
        .into_iter()
        .filter(|frame| frame["type"] == "compact")
        .collect();
    assert_eq!(requests.len(), 1);
    let id = requests[0]["id"].as_str().unwrap();
    assert!(id.contains(&command.to_string()), "{id}");
    assert!(
        !format!("{events:?}").contains("synthetic summary"),
        "compaction result text must not enter events: {events:?}"
    );
    bench.close().await;
}

#[tokio::test]
async fn compact_delayed_aborted_failure_and_duplicate_finish_once() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let script = compact_script(vec![
        compact_started(),
        json!({
            "type": "compaction_end",
            "reason": "manual",
            "aborted": true,
            "willRetry": false,
        }),
        compact_failure_response("Compaction cancelled SYNTHETIC-SECRET"),
    ]);
    let mut bench = Bench::scripted(&script, &["--compact-gate", gate.as_str()]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::NotApplicable
    );
    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let started = matches!(event, AdapterEvent::CompactionStarted { manual: true });
        events.push(event);
        if started {
            break;
        }
    }
    await_compact_hold(&hold, &mut bench, &mut events).await;
    release_compact_gate(&hold).await;
    let tail = until_compacted(&mut bench).await;
    events.extend(tail);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1,
        "{events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: true,
            ok: false,
            ..
        }
    )));
    let debug = format!("{events:?}");
    assert!(!debug.contains("SYNTHETIC-SECRET"), "{debug}");
    assert!(!debug.contains("Compaction cancelled"), "{debug}");
    let requests: Vec<_> = bench
        .requests()
        .into_iter()
        .filter(|frame| frame["type"] == "compact")
        .collect();
    assert_eq!(requests.len(), 1, "the duplicate must not reach the CLI");
    bench.close().await;
}

#[tokio::test]
async fn compact_rejects_malformed_wrong_or_unrelated_results() {
    let cases: Vec<(&str, String, Vec<&str>)> = vec![
        (
            "null data",
            compact_script(vec![
                compact_started(),
                compact_ok_end(120),
                json!({"type": "response", "command": "compact", "success": true, "data": null}),
            ]),
            Vec::new(),
        ),
        (
            "missing result fields",
            compact_script(vec![json!({
                "type": "response",
                "command": "compact",
                "success": true,
                "data": {"summary": "s", "tokensBefore": 10},
            })]),
            Vec::new(),
        ),
        (
            "wrong command",
            compact_script(vec![
                compact_started(),
                compact_ok_end(120),
                json!({
                    "type": "response",
                    "command": "other",
                    "success": true,
                    "data": synthetic_compaction_result(120),
                }),
            ]),
            Vec::new(),
        ),
        (
            "auto compaction is not the manual command",
            compact_script(vec![
                json!({"type": "compaction_start", "reason": "threshold"}),
                json!({
                    "type": "compaction_end",
                    "reason": "threshold",
                    "result": synthetic_compaction_result(120),
                    "aborted": false,
                    "willRetry": false,
                }),
                compact_failure_response("Nothing to compact (session too small)"),
            ]),
            Vec::new(),
        ),
        (
            "aborted end despite success response",
            compact_script(vec![
                compact_started(),
                json!({
                    "type": "compaction_end",
                    "reason": "manual",
                    "aborted": true,
                    "willRetry": false,
                }),
                compact_success_response(120),
            ]),
            Vec::new(),
        ),
        (
            "started but no end",
            compact_script(vec![compact_started(), compact_success_response(120)]),
            Vec::new(),
        ),
        (
            "stale success is ignored before real refusal",
            compact_script(vec![compact_failure_response(
                "Nothing to compact (session too small)",
            )]),
            vec!["--compact-stale-success"],
        ),
    ];
    for (name, script, flags) in cases {
        let mut bench = Bench::scripted(&script, &flags);
        bench.start_ok().await;
        assert_eq!(
            bench.adapter.compact(Uuid::now_v7()).await,
            CompactOutcome::Accepted,
            "{name}"
        );
        let events = until_compacted(&mut bench).await;
        assert!(
            matches!(events.last(), Some(AdapterEvent::Compacted { ok: false })),
            "{name}: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
                .count(),
            1,
            "{name}: {events:?}"
        );
        if name == "auto compaction is not the manual command" {
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    AdapterEvent::CompactionFinished {
                        manual: false,
                        ok: true,
                        ..
                    }
                )),
                "{name}: {events:?}"
            );
            assert!(!events.iter().any(|event| matches!(
                event,
                AdapterEvent::CompactionStarted { manual: true }
                    | AdapterEvent::CompactionFinished { manual: true, .. }
            )));
        }
        if name == "started but no end" {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(
                        event,
                        AdapterEvent::CompactionFinished {
                            manual: true,
                            ok: false,
                            ..
                        }
                    ))
                    .count(),
                1,
                "the open episode is closed as failed once: {events:?}"
            );
        }
        bench.close().await;
    }
}

#[tokio::test]
async fn compact_contradictory_valid_results_fail() {
    let event_result = synthetic_compaction_result_with("summary event", "entry-event", 120);
    let response_result =
        synthetic_compaction_result_with("summary response", "entry-response", 130);
    let script = compact_script(vec![
        compact_started(),
        json!({
            "type": "compaction_end",
            "reason": "manual",
            "result": event_result,
            "aborted": false,
            "willRetry": false,
        }),
        json!({
            "type": "response",
            "command": "compact",
            "success": true,
            "data": response_result,
        }),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let events = until_compacted(&mut bench).await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: true,
            ok: true,
            pre_tokens: 120,
            ..
        }
    )));
    let debug = format!("{events:?}");
    assert!(!debug.contains("summary event"), "{debug}");
    assert!(!debug.contains("summary response"), "{debug}");
    bench.close().await;
}

#[tokio::test]
async fn compact_stale_terminal_before_genuine_start_does_not_override() {
    let real = synthetic_compaction_result_with("summary real", "entry-real", 200);
    let cases = [
        (
            "stale failed",
            json!({
                "type": "compaction_end",
                "reason": "manual",
                "aborted": false,
                "willRetry": false,
                "errorMessage": "Compaction failed: synthetic stale",
            }),
        ),
        (
            "stale valid",
            json!({
                "type": "compaction_end",
                "reason": "manual",
                "result": synthetic_compaction_result_with("summary stale", "entry-stale", 1),
                "aborted": false,
                "willRetry": false,
            }),
        ),
    ];
    for (name, stale_end) in cases {
        let script = compact_script(vec![
            stale_end,
            compact_started(),
            json!({
                "type": "compaction_end",
                "reason": "manual",
                "result": real.clone(),
                "aborted": false,
                "willRetry": false,
            }),
            json!({
                "type": "response",
                "command": "compact",
                "success": true,
                "data": real.clone(),
            }),
        ]);
        let mut bench = Bench::scripted(&script, &[]);
        bench.start_ok().await;
        assert_eq!(
            bench.adapter.compact(Uuid::now_v7()).await,
            CompactOutcome::Accepted,
            "{name}"
        );
        let events = until_compacted(&mut bench).await;
        assert!(
            matches!(events.last(), Some(AdapterEvent::Compacted { ok: true })),
            "{name}: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
                .count(),
            1,
            "{name}: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::CompactionFinished {
                manual: true,
                ok: true,
                pre_tokens: 200,
                ..
            }
        )));
        let debug = format!("{events:?}");
        assert!(!debug.contains("summary real"), "{name}: {debug}");
        assert!(!debug.contains("summary stale"), "{name}: {debug}");
        bench.close().await;
    }
}

#[tokio::test]
async fn compact_genuine_pi_failure_shape_fails_once() {
    let script = compact_script(vec![
        compact_started(),
        json!({
            "type": "compaction_end",
            "reason": "manual",
            "aborted": false,
            "willRetry": false,
            "errorMessage": "Compaction failed: Nothing to compact (session too small)",
        }),
        compact_failure_response("Compaction failed: Nothing to compact (session too small)"),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let events = until_compacted(&mut bench).await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: true,
            ok: false,
            ..
        }
    )));
    let debug = format!("{events:?}");
    assert!(!debug.contains("Nothing to compact"), "{debug}");
    bench.close().await;
}

#[tokio::test]
async fn compact_started_without_end_switches_phase_and_closes_once() {
    let script = compact_script(vec![compact_started(), compact_success_response(120)]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let events = until_compacted(&mut bench).await;
    let last_phase = events
        .iter()
        .rev()
        .find_map(|event| match event {
            AdapterEvent::Phase { phase, .. } => Some(phase.clone()),
            _ => None,
        })
        .expect("phase events");
    assert!(matches!(last_phase, Phase::Generating), "{events:?}");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::CompactionStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                AdapterEvent::CompactionFinished {
                    manual: true,
                    ok: false,
                    ..
                }
            ))
            .count(),
        1,
        "{events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    bench.close().await;
}

#[tokio::test]
async fn compact_interleaved_auto_episode_stays_open_for_its_own_end() {
    let script = compact_script(vec![
        json!({"type": "compaction_start", "reason": "threshold"}),
        compact_started(),
        compact_failure_response("Nothing to compact (session too small)"),
        json!({
            "type": "compaction_end",
            "reason": "threshold",
            "result": synthetic_compaction_result(120),
            "aborted": false,
            "willRetry": false,
        }),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let done = matches!(
            event,
            AdapterEvent::CompactionFinished {
                manual: false,
                ok: true,
                ..
            }
        );
        events.push(event);
        if done {
            break;
        }
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1,
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::Compacted { ok: false }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionFinished { manual: true, .. }))
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                AdapterEvent::CompactionFinished {
                    manual: false,
                    ok: true,
                    ..
                }
            ))
            .count(),
        1
    );
    bench.close().await;
}

#[tokio::test]
async fn compact_rejected_while_auto_episode_open_keeps_it_for_its_end() {
    let script = compact_script(vec![
        json!({"type": "compaction_start", "reason": "threshold"}),
        compact_failure_response("Nothing to compact (session too small)"),
        json!({
            "type": "compaction_end",
            "reason": "threshold",
            "result": synthetic_compaction_result(120),
            "aborted": false,
            "willRetry": false,
        }),
    ]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let done = matches!(
            event,
            AdapterEvent::CompactionFinished {
                manual: false,
                ok: true,
                pre_tokens: 120,
                ..
            }
        );
        events.push(event);
        if done {
            break;
        }
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::Compacted { ok: false }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: false,
            ok: true,
            pre_tokens: 120,
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionFinished { manual: true, .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionStarted { manual: true }))
    );
    bench.close().await;
}

async fn await_marker(path: &Path) {
    let mut attempts = 0;
    while !path.exists() {
        attempts += 1;
        assert!(attempts < 100_000, "{} never appeared", path.display());
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn compact_transport_write_failure_stops_without_false_receipt() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::new(
        &evidence_path("turn"),
        &["--break-stdin-gate", gate.as_str()],
    );
    bench.start_ok().await;
    await_marker(&hold.path().join("break-ready")).await;
    UnixStream::connect(hold.path().join("break-release.sock"))
        .await
        .expect("break release socket");
    await_marker(&hold.path().join("stdin-broken")).await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let event = bench.event().await;
    assert!(
        matches!(
            &event,
            AdapterEvent::Diagnostic {
                kind: "pi_rpc_write_failed",
                required: true,
                ..
            }
        ),
        "{event:?}"
    );
    let mut events = vec![event];
    loop {
        let event = bench.event().await;
        let exited = matches!(event, AdapterEvent::ProcessExited { .. });
        events.push(event);
        if exited {
            break;
        }
    }
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::Compacted { .. })),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::CompactionStarted { .. } | AdapterEvent::CompactionFinished { .. }
        )),
        "{events:?}"
    );
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Failed
    );
    bench.close().await;
}

#[tokio::test]
async fn compact_ignores_other_rpc_responses_and_extension_events() {
    let script = compact_script(vec![
        json!({
            "type": "extension_error",
            "extensionPath": "command:synthetic",
            "event": "command",
            "error": "SYNTHETIC-EXTENSION-ERROR",
        }),
        json!({
            "type": "extension_ui_request",
            "id": "note-1",
            "method": "notify",
            "notifyType": "info",
            "message": "ignored notice",
        }),
        compact_started(),
        compact_ok_end(120),
        compact_success_response(120),
    ]);
    let mut bench = Bench::scripted(&script, &["--compact-other-rpc"]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let events = until_compacted(&mut bench).await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "extension_error",
            ..
        }
    )));
    assert!(!format!("{events:?}").contains("SYNTHETIC-EXTENSION-ERROR"));
    bench.close().await;
}

#[tokio::test]
async fn compact_terminal_without_start_closes_once() {
    let script = compact_script(vec![compact_ok_end(120), compact_success_response(120)]);
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let events = until_compacted(&mut bench).await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: true,
            ok: true,
            pre_tokens: 120,
            ..
        }
    )));
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
            .count(),
        1
    );
    bench.close().await;
}

#[tokio::test]
async fn compact_lost_cli_clears_without_inventing_result() {
    for flags in [
        vec!["--exit-on", "compact"],
        vec!["--compact-exit-after-start"],
    ] {
        let mut bench = Bench::new(&evidence_path("compaction"), &flags);
        bench.start_ok().await;
        assert_eq!(
            bench.adapter.compact(Uuid::now_v7()).await,
            CompactOutcome::Accepted
        );
        let mut events = Vec::new();
        loop {
            let event = bench.event().await;
            let exited = matches!(event, AdapterEvent::ProcessExited { .. });
            events.push(event);
            if exited {
                break;
            }
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::Compacted { .. })),
            "{flags:?}: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::CompactionFinished { .. })),
            "{flags:?}: {events:?}"
        );
        if flags.len() == 1 {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, AdapterEvent::CompactionStarted { manual: true }))
            );
        }
        assert_eq!(
            bench.adapter.compact(Uuid::now_v7()).await,
            CompactOutcome::Failed
        );
        bench.close().await;
    }
}

#[tokio::test]
async fn prompt_refused_while_compacting_is_rejected_with_pi_text() {
    let mut bench = Bench::new(&evidence_path("compaction"), &["--prompt-refused"]);
    bench.start_ok().await;
    match bench.transmit(&bench.input("While compacting")).await {
        TransmitOutcome::Rejected(reason) => {
            assert!(reason.contains("compaction is in progress"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
    bench.close().await;
}

#[tokio::test]
async fn image_in_a_tool_result_becomes_media() {
    let script = r#"> {"id":"c0","message":"Show it","type":"prompt"}
{"id":"c0","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
{"type":"agent_start"}
{"type":"turn_start"}
{"type":"message_start","message":{"role":"user","content":[{"type":"text","text":"Show it"}]}}
{"type":"tool_execution_start","toolCallId":"call_1","toolName":"read","args":{"path":"/srv/pi-test/pixel.png"}}
{"type":"tool_execution_end","toolCallId":"call_1","toolName":"read","result":{"content":[{"type":"image","data":"aW1hZ2U="}]},"isError":false,"durationMs":1}
{"type":"agent_settled","aborted":false}
"#;
    let mut bench = Bench::scripted(script, &[]);
    bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Show it")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(matches!(
        events
            .iter()
            .find(|event| matches!(event, AdapterEvent::Media { .. })),
        Some(AdapterEvent::Media {
            source: canterlot_worker::adapter::MediaSource::Base64(data),
            ..
        }) if data == "aW1hZ2U="
    ));
    bench.close().await;
}

/// Дождаться метки двойника удержанного кадра `prompt`, не теряя готовые события.
async fn await_prompt_requested(bench: &mut Bench, requested: &Path, seen: &mut Vec<AdapterEvent>) {
    let mut attempts = 0;
    while !requested.exists() {
        if let Some(event) = poll_once(&mut bench.adapter).await {
            seen.push(event);
        }
        attempts += 1;
        assert!(
            attempts < 100_000,
            "the fake never held the prompt response"
        );
        tokio::task::yield_now().await;
    }
}

/// Пропуск удержанного ответа `prompt` одним подключением к сокету двойника:
/// слушатель связан до метки, поэтому connect после метки не гоняется за файлом.
async fn release_prompt_gate(hold: &TempDir) {
    UnixStream::connect(hold.path().join("prompt-release.sock"))
        .await
        .expect("prompt gate socket");
}

fn positions<F: Fn(&AdapterEvent) -> bool>(events: &[AdapterEvent], f: F) -> Vec<usize> {
    events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| f(event).then_some(index))
        .collect()
}

fn accepted_positions(events: &[AdapterEvent], command: Uuid) -> Vec<usize> {
    positions(
        events,
        |event| matches!(event, AdapterEvent::InputAccepted { command_id } if *command_id == command),
    )
}

fn finished_positions(events: &[AdapterEvent]) -> Vec<usize> {
    positions(events, |event| {
        matches!(event, AdapterEvent::RunFinished { .. })
    })
}

/// Запоздалое подтверждение `started` после срока: приём доказан ровно один
/// раз и раньше конца хода, ввод не отправляется повторно, следующий ход с тем
/// же текстом не путается с первым.
#[tokio::test]
async fn late_started_response_after_timeout_proves_acceptance_once() {
    let started = json!({"type": "response", "command": "prompt", "success": true,
                         "data": {"disposition": "started"}});
    let outputs = vec![
        started.clone(),
        json!({"type": "agent_start"}),
        json!({"type": "agent_settled", "aborted": false}),
    ];
    let script = prompt_script(&[
        (
            json!({"type": "prompt", "message": "Say hi"}),
            outputs.clone(),
        ),
        (json!({"type": "prompt", "message": "Say hi"}), outputs),
    ]);
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::scripted_with_deadline(
        &script,
        &["--prompt-gate", gate.as_str()],
        Duration::from_secs(2),
    );
    bench.start_ok().await;
    let input = bench.input("Say hi");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let mut seen = Vec::new();
    await_prompt_requested(&mut bench, &hold.path().join("prompt-requested"), &mut seen).await;
    release_prompt_gate(&hold).await;
    let (end, events) = bench.until_finished().await;
    seen.extend(events);
    assert_eq!(end, RunEnd::Completed);
    let accepted = accepted_positions(&seen, command_id);
    let finished = finished_positions(&seen);
    assert_eq!(accepted.len(), 1, "{seen:?}");
    assert_eq!(finished.len(), 1, "{seen:?}");
    assert!(
        accepted[0] < finished[0],
        "acceptance must precede the run end: {seen:?}"
    );
    bench.expect_awaiting_input().await;
    let proof = format!("c_{command_id}_1");
    let sent: Vec<_> = bench
        .requests()
        .into_iter()
        .filter(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("prompt")
                && frame.get("id").and_then(Value::as_str) == Some(proof.as_str())
        })
        .collect();
    assert_eq!(sent.len(), 1, "the prompt must be transmitted exactly once");
    // Следующий ход с тем же текстом идёт обычным путём и не наследует приём.
    let second = bench.input("Say hi");
    let second_id = second.command_id;
    assert!(matches!(
        bench.transmit(&second).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == second_id
        )),
        "{events:?}"
    );
    assert!(
        accepted_positions(&events, command_id).is_empty(),
        "{events:?}"
    );
    bench.expect_awaiting_input().await;
    bench.close().await;
}

/// Запоздалое `handled` с ошибкой команды до срока: явный отказ той же команды
/// виден только в диагностике, ход закрывается отказом ровно один раз.
#[tokio::test]
async fn late_handled_with_command_error_before_timeout_fails_once() {
    let error = command_error_frame(
        "command:boom",
        "command",
        json!("BOOM_SYNTHETIC_125 secret-arg-125"),
    );
    let script = prompt_script(&[(
        json!({"type": "prompt", "message": "/boom secret-arg-125"}),
        vec![error, handled_response()],
    )]);
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::scripted_with_deadline(
        &script,
        &["--prompt-gate", gate.as_str()],
        Duration::from_secs(2),
    );
    bench.start_ok().await;
    let input = bench.input("/boom secret-arg-125");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let mut seen = Vec::new();
    await_prompt_requested(&mut bench, &hold.path().join("prompt-requested"), &mut seen).await;
    release_prompt_gate(&hold).await;
    let (end, events) = bench.until_finished().await;
    seen.extend(events);
    assert_eq!(end, RunEnd::Failed);
    let accepted = accepted_positions(&seen, command_id);
    let finished = finished_positions(&seen);
    assert_eq!(accepted.len(), 1, "{seen:?}");
    assert_eq!(finished.len(), 1, "{seen:?}");
    assert!(accepted[0] < finished[0], "{seen:?}");
    bench.expect_awaiting_input().await;
    // Диагностика кадра ошибки сохраняется, но её текст наружу не уходит.
    let mut attempts = 0;
    loop {
        if seen.iter().any(|event| {
            matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "extension_error")
        }) {
            break;
        }
        if let Some(event) = poll_once(&mut bench.adapter).await {
            seen.push(event);
        } else {
            attempts += 1;
            assert!(
                attempts < 100_000,
                "the extension_error diagnostic was lost: {seen:?}"
            );
            tokio::task::yield_now().await;
        }
    }
    assert!(
        !format!("{seen:?}").contains("BOOM_SYNTHETIC_125"),
        "{seen:?}"
    );
    bench.close().await;
}

/// Запоздалое `handled` с ошибкой команды после срока: кадр ошибки приходит
/// раньше запоздалого ответа и так же закрывает ход отказом.
#[tokio::test]
async fn late_handled_with_command_error_after_timeout_fails_once() {
    let error = command_error_frame(
        "command:boom",
        "command",
        json!("BOOM_SYNTHETIC_125 secret-arg-125"),
    );
    let script = prompt_script(&[(
        json!({"type": "prompt", "message": "/boom secret-arg-125"}),
        vec![error, handled_response()],
    )]);
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::scripted_with_deadline(
        &script,
        &["--prompt-gate-all", gate.as_str()],
        Duration::from_secs(2),
    );
    bench.start_ok().await;
    let input = bench.input("/boom secret-arg-125");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let mut seen = Vec::new();
    await_prompt_requested(&mut bench, &hold.path().join("prompt-requested"), &mut seen).await;
    release_prompt_gate(&hold).await;
    let (end, events) = bench.until_finished().await;
    seen.extend(events);
    assert_eq!(end, RunEnd::Failed);
    let accepted = accepted_positions(&seen, command_id);
    let finished = finished_positions(&seen);
    assert_eq!(accepted.len(), 1, "{seen:?}");
    assert_eq!(finished.len(), 1, "{seen:?}");
    assert!(accepted[0] < finished[0], "{seen:?}");
    bench.expect_awaiting_input().await;
    bench.close().await;
}

/// Запоздалый явный отказ по тому же id ничего не доказывает: следующий за ним
/// успех по тому же id не воскрешает приём, а следующий ввод идёт чисто.
#[tokio::test]
async fn late_refusal_after_timeout_poisons_the_proof() {
    let refused = json!({"type": "response", "command": "prompt", "success": false,
                         "error": "late refusal"});
    let started = json!({"type": "response", "command": "prompt", "success": true,
                         "data": {"disposition": "started"}});
    let script = prompt_script(&[
        (
            json!({"type": "prompt", "message": "Say hi"}),
            vec![
                refused,
                started.clone(),
                json!({"type": "agent_start"}),
                json!({"type": "agent_settled", "aborted": false}),
            ],
        ),
        (
            json!({"type": "prompt", "message": "again"}),
            vec![
                started,
                json!({"type": "agent_start"}),
                json!({"type": "agent_settled", "aborted": false}),
            ],
        ),
    ]);
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::scripted_with_deadline(
        &script,
        &["--prompt-gate", gate.as_str()],
        Duration::from_secs(2),
    );
    bench.start_ok().await;
    let input = bench.input("Say hi");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let mut seen = Vec::new();
    await_prompt_requested(&mut bench, &hold.path().join("prompt-requested"), &mut seen).await;
    release_prompt_gate(&hold).await;
    let (end, events) = bench.until_finished().await;
    seen.extend(events);
    assert_eq!(end, RunEnd::Completed);
    assert!(
        seen.iter().any(|event| matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == command_id
        )),
        "the real turn still finishes under the original command, not nil: {seen:?}"
    );
    assert_eq!(finished_positions(&seen).len(), 1, "{seen:?}");
    assert!(
        accepted_positions(&seen, command_id).is_empty(),
        "a late refusal must not prove acceptance: {seen:?}"
    );
    assert!(
        !seen.iter().any(|event| matches!(
            event,
            AdapterEvent::InputRejected { command_id: rejected, .. } if *rejected == command_id
        )),
        "a late refusal must not silently resolve the pause: {seen:?}"
    );
    bench.expect_awaiting_input().await;
    let second = bench.input("again");
    let second_id = second.command_id;
    assert!(matches!(
        bench.transmit(&second).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == second_id
    )));
    bench.expect_awaiting_input().await;
    bench.close().await;
}

/// Испорченный запоздалый ответ отравляет только доказательство: хороший
/// дубликат следом приём не воскрешает, а настоящий ход завершается ровно
/// один раз под исходной командой; следующий ввод идёт чисто.
#[tokio::test]
async fn malformed_late_response_then_real_turn_finishes_under_the_same_command() {
    let malformed = json!({"type": "response", "command": "prompt", "success": true,
                           "data": {"disposition": "bogus"}});
    let started = json!({"type": "response", "command": "prompt", "success": true,
                         "data": {"disposition": "started"}});
    let script = prompt_script(&[
        (
            json!({"type": "prompt", "message": "Say hi"}),
            vec![
                malformed,
                started.clone(),
                json!({"type": "agent_start"}),
                json!({"type": "agent_settled", "aborted": false}),
            ],
        ),
        (
            json!({"type": "prompt", "message": "again"}),
            vec![
                started,
                json!({"type": "agent_start"}),
                json!({"type": "agent_settled", "aborted": false}),
            ],
        ),
    ]);
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::scripted_with_deadline(
        &script,
        &["--prompt-gate", gate.as_str()],
        Duration::from_secs(2),
    );
    bench.start_ok().await;
    let input = bench.input("Say hi");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let mut seen = Vec::new();
    await_prompt_requested(&mut bench, &hold.path().join("prompt-requested"), &mut seen).await;
    release_prompt_gate(&hold).await;
    let (end, events) = bench.until_finished().await;
    seen.extend(events);
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(finished_positions(&seen).len(), 1, "{seen:?}");
    assert!(
        seen.iter().any(|event| matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == command_id
        )),
        "the finish belongs to the original command, not nil: {seen:?}"
    );
    assert!(
        accepted_positions(&seen, command_id).is_empty(),
        "a malformed reply must not prove acceptance: {seen:?}"
    );
    assert!(
        !seen.iter().any(|event| matches!(
            event,
            AdapterEvent::InputRejected { command_id: rejected, .. } if *rejected == command_id
        )),
        "a malformed reply must not manufacture a rejection either: {seen:?}"
    );
    bench.expect_awaiting_input().await;
    let second = bench.input("again");
    let second_id = second.command_id;
    assert!(matches!(
        bench.transmit(&second).await,
        TransmitOutcome::Accepted(_)
    ));
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == second_id
    )));
    bench.expect_awaiting_input().await;
    bench.close().await;
}

/// Явный отказ — последнее слово Pi: ни приёма, ни отказа, ни конца хода
/// адаптер не синтезирует. Ввод остаётся неподтверждённым у супервизора,
/// пауза стоит, повторной отправки нет; свидетель-кадр после отказа в том
/// же потоке доказывает, что отказ уже разобран.
#[tokio::test]
async fn late_refusal_as_the_last_event_leaves_the_input_unconfirmed() {
    let refused = json!({"type": "response", "command": "prompt", "success": false,
                         "error": "late refusal"});
    let script = prompt_script(&[(
        json!({"type": "prompt", "message": "Say hi"}),
        vec![refused, json!({"type": "canterlot_witness"})],
    )]);
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::scripted_with_deadline(
        &script,
        &["--prompt-gate", gate.as_str()],
        Duration::from_secs(2),
    );
    bench.start_ok().await;
    let input = bench.input("Say hi");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let mut seen = Vec::new();
    await_prompt_requested(&mut bench, &hold.path().join("prompt-requested"), &mut seen).await;
    release_prompt_gate(&hold).await;
    let mut attempts = 0;
    loop {
        if seen.iter().any(|event| {
            matches!(
                event,
                AdapterEvent::Diagnostic { kind, .. } if *kind == "unknown_event"
            )
        }) {
            break;
        }
        if let Some(event) = poll_once(&mut bench.adapter).await {
            seen.push(event);
        } else {
            attempts += 1;
            assert!(
                attempts < 100_000,
                "the witness frame after the refusal never arrived: {seen:?}"
            );
            tokio::task::yield_now().await;
        }
    }
    assert!(
        accepted_positions(&seen, command_id).is_empty(),
        "a late refusal proves no acceptance: {seen:?}"
    );
    assert!(
        !seen.iter().any(|event| matches!(
            event,
            AdapterEvent::InputRejected { command_id: rejected, .. } if *rejected == command_id
        )),
        "a late refusal is not turned into a rejection: {seen:?}"
    );
    assert!(
        finished_positions(&seen).is_empty(),
        "no completion is synthesized from a refusal: {seen:?}"
    );
    bench.close().await;
}

/// Ответ, пришедший после конца хода, приём не воскрешает и ход не переоткрывает.
#[tokio::test]
async fn late_response_after_the_turn_finished_is_ignored() {
    let started = json!({"type": "response", "command": "prompt", "success": true,
                         "data": {"disposition": "started"}});
    let script = prompt_script(&[(
        json!({"type": "prompt", "message": "Say hi"}),
        vec![
            started,
            json!({"type": "agent_start"}),
            json!({"type": "agent_settled", "aborted": false}),
        ],
    )]);
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::scripted_with_deadline(
        &script,
        &["--prompt-response-late", gate.as_str()],
        Duration::from_secs(2),
    );
    bench.start_ok().await;
    let input = bench.input("Say hi");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let mut seen = Vec::new();
    await_prompt_requested(&mut bench, &hold.path().join("prompt-requested"), &mut seen).await;
    release_prompt_gate(&hold).await;
    let (end, events) = bench.until_finished().await;
    seen.extend(events);
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(finished_positions(&seen).len(), 1, "{seen:?}");
    assert!(
        accepted_positions(&seen, command_id).is_empty(),
        "a proof after the turn end must not reopen it: {seen:?}"
    );
    bench.expect_awaiting_input().await;
    bench.close().await;
}

#[tokio::test]
async fn run_finish_survives_a_dropped_next_event_while_stats_are_awaited() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::new(&evidence_path("turn"), &["--stats-gate", gate.as_str()]);
    bench.start_ok().await;
    let input = bench.input("Say hi");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    // Сопровождение опрашивает события по одному и бросает будущее, если оно
    // не готово. Ждём, пока двойник получит get_session_stats: значит, кадр
    // agent_settled уже переведён, а RunFinished ждёт ответа.
    let requested = hold.path().join("stats-requested");
    let mut seen = Vec::new();
    let mut attempts = 0;
    loop {
        if let Some(event) = poll_once(&mut bench.adapter).await {
            seen.push(event);
        } else if requested.exists() {
            break;
        } else {
            attempts += 1;
            assert!(
                attempts < 100_000,
                "the fake never received get_session_stats"
            );
            tokio::task::yield_now().await;
        }
    }
    // Ответ приходит уже после отмены будущего.
    fs::write(hold.path().join("stats-release"), b"").unwrap();
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let finished: Vec<_> = seen
        .iter()
        .chain(events.iter())
        .filter_map(|event| match event {
            AdapterEvent::RunFinished {
                input_command_id,
                context_tokens,
                context_window_tokens,
                ..
            } => Some((*input_command_id, *context_tokens, *context_window_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(finished, vec![(command_id, 42, 32000)]);
    bench.expect_awaiting_input().await;
    // Повторного конца хода и второй готовности нет.
    for _ in 0..4 {
        if let Some(event) = poll_once(&mut bench.adapter).await {
            assert!(
                !matches!(
                    event,
                    AdapterEvent::RunFinished { .. }
                        | AdapterEvent::Phase {
                            phase: Phase::AwaitingInput,
                            ..
                        }
                ),
                "RunFinished and AwaitingInput must arrive exactly once: {event:?}"
            );
        }
    }
    bench.close().await;
}

#[tokio::test]
async fn broker_call_during_the_stats_wait_is_served_and_nothing_is_lost() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let mut bench = Bench::new(&evidence_path("turn"), &["--stats-gate", gate.as_str()]);
    bench.start_ok().await;
    // Второй клиент relay, как MCP-хост Pi: вызов идёт по сокету исполнения.
    let config: Value =
        serde_json::from_slice(&fs::read(bench.exec.join("pi-agent/mcp.json")).expect("mcp.json"))
            .unwrap();
    let secret = config["mcpServers"]["canterlot"]["env"]["CANTERLOT_MCP_SECRET"]
        .as_str()
        .expect("relay secret")
        .to_owned();
    let socket = config["mcpServers"]["canterlot"]["args"]
        .as_array()
        .expect("args")
        .windows(2)
        .find(|pair| pair[0] == "--socket")
        .map(|pair| pair[1].as_str().expect("socket").to_owned())
        .expect("socket arg");
    let stream = UnixStream::connect(&socket).await.expect("connect relay");
    let (read, mut sink) = stream.into_split();
    sink.write_all(relay_hello(&secret).as_bytes())
        .await
        .unwrap();
    sink.flush().await.unwrap();
    let mut reader = BufReader::new(read);

    let input = bench.input("Say hi");
    let command_id = input.command_id;
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    // Двойник получил get_session_stats и держит ответ: RunFinished ждёт его.
    let requested = hold.path().join("stats-requested");
    let mut seen: Vec<AdapterEvent> = Vec::new();
    let mut attempts = 0;
    while !requested.exists() {
        if let Some(event) = poll_once(&mut bench.adapter).await {
            seen.push(event);
        }
        attempts += 1;
        assert!(
            attempts < 100_000,
            "the fake never received get_session_stats"
        );
        tokio::task::yield_now().await;
    }
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunFinished { .. })),
        "RunFinished must wait for the stats reply"
    );
    attempts = 0;

    // Вызов canterlot по relay приходит, пока ждём статистику: брокер не стоит.
    write_line(
        &mut sink,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "memory_search", "arguments": {"query": "broker"}},
        }),
    )
    .await;
    let call_id = loop {
        if let Some(event) = poll_once(&mut bench.adapter).await {
            let call_id = if let AdapterEvent::AgentCall {
                call_id,
                tool,
                arguments,
            } = &event
            {
                assert_eq!(tool, "memory.search");
                assert_eq!(arguments["query"], "broker");
                Some(*call_id)
            } else {
                None
            };
            seen.push(event);
            if let Some(call_id) = call_id {
                break call_id;
            }
        }
        attempts += 1;
        assert!(
            attempts < 100_000,
            "the MCP call did not reach the adapter while the stats wait was open"
        );
        tokio::task::yield_now().await;
    };
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunFinished { .. })),
        "the broker call must be served before the stats deadline"
    );
    let adapter: &mut dyn Adapter = &mut bench.adapter;
    adapter
        .agent_call_result(call_id, AgentCallResult::Ok(json!({"text": "found"})))
        .await;
    let reply = tokio::time::timeout(WAIT, read_json(&mut reader))
        .await
        .expect("broker reply through Adapter dispatch");
    assert_eq!(reply["id"], json!(7));
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("found")),
        "{reply}"
    );

    // Ответ статистики приходит уже после отмены будущего; конец хода один.
    fs::write(hold.path().join("stats-release"), b"").unwrap();
    let (end, events) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    let mut all = seen;
    all.extend(events);
    let finished: Vec<_> = all
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::RunFinished {
                input_command_id,
                context_tokens,
                context_window_tokens,
                ..
            } => Some((*input_command_id, *context_tokens, *context_window_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(finished, vec![(command_id, 42, 32000)]);
    assert_eq!(
        all.iter()
            .filter(|event| matches!(event, AdapterEvent::AgentCall { .. }))
            .count(),
        1,
        "the broker event must arrive exactly once"
    );
    bench.expect_awaiting_input().await;
    // Повторного конца хода, готовности и вызова нет.
    for _ in 0..4 {
        if let Some(event) = poll_once(&mut bench.adapter).await {
            assert!(
                !matches!(
                    event,
                    AdapterEvent::RunFinished { .. }
                        | AdapterEvent::Phase {
                            phase: Phase::AwaitingInput,
                            ..
                        }
                        | AdapterEvent::AgentCall { .. }
                ),
                "RunFinished, AwaitingInput and the broker call must arrive exactly once: {event:?}"
            );
        }
    }
    bench.close().await;
}

#[tokio::test]
async fn text_only_model_gets_the_picture_path_without_a_native_block() {
    let dir = TempDir::new().unwrap();
    let picture = dir.path().join("pixel.png");
    fs::write(&picture, b"png").unwrap();
    let mut bench = Bench::new(&evidence_path("turn"), &["--text-only-model"]);
    bench.start_ok().await;
    let mut input = bench.input("look at the picture");
    input.files = vec![canterlot_worker::adapter::LocalFile {
        path: picture.clone(),
        name: "pixel.png".into(),
        mime: "image/png".into(),
        size: 3,
        image: true,
    }];
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    bench.until_finished().await;
    let prompt = bench
        .requests()
        .into_iter()
        .find(|frame| frame.get("type").and_then(Value::as_str) == Some("prompt"))
        .expect("prompt frame");
    assert!(prompt.get("images").is_none(), "{prompt}");
    let message = prompt["message"].as_str().unwrap();
    assert!(
        message.contains("pixel.png (image/png, 3 bytes):"),
        "{message}"
    );
    assert!(
        message.contains(picture.to_string_lossy().as_ref()),
        "{message}"
    );
    bench.close().await;
}

fn block_ids(events: &[AdapterEvent]) -> HashSet<Uuid> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted { block_id, .. } => Some(*block_id),
            _ => None,
        })
        .collect()
}

/// Тексты закрытых блоков по порядку.
fn final_texts(events: &[AdapterEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockFinal { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn arg_value(args: &[Value], flag: &str) -> Option<String> {
    let index = args.iter().position(|value| value.as_str() == Some(flag))?;
    args.get(index + 1)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn start_positions(frames: &[Value]) -> Vec<usize> {
    frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| frame.get("fake_pi_start").is_some())
        .map(|(index, _)| index)
        .collect()
}

fn prompt_position(frames: &[Value], text: &str) -> Option<usize> {
    frames.iter().position(|frame| {
        frame.get("type").and_then(Value::as_str) == Some("prompt")
            && frame.get("message").and_then(Value::as_str) == Some(text)
    })
}

#[tokio::test]
async fn instruction_change_restarts_on_the_same_session_file() {
    let mut bench = Bench::fixture("turn");
    let first = bench.start_ok().await;
    let session = first.native_conversation_id.clone();
    assert!(matches!(
        bench.transmit(&bench.input("First")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (_, before) = bench.until_finished().await;
    bench.expect_awaiting_input().await;

    let mut input = bench.input("Second");
    input.settings = Some(SettingsChange {
        instructions: Some(preset("CANARY_B")),
        ..SettingsChange::default()
    });
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    assert!(matches!(
        bench.event().await,
        AdapterEvent::CliRestarted { cli_pid, .. } if cli_pid != first.cli_pid
    ));
    let instructions = fs::read_to_string(bench.exec.join("canterlot-instructions.md")).unwrap();
    assert!(instructions.contains("CANARY_B"), "{instructions}");
    assert!(!bench.exec.join("pi-agent/AGENTS.md").exists());

    let frames = bench.log_frames();
    let starts = start_positions(&frames);
    assert_eq!(starts.len(), 2, "one start and one restart");
    let args = frames[starts[1]]["fake_pi_start"]["args"]
        .as_array()
        .unwrap();
    assert!(
        args.iter()
            .any(|arg| arg.as_str() == Some("--no-context-files"))
    );
    assert!(arg_value(args, "--append-system-prompt").is_some());
    assert_eq!(
        arg_value(args, "--session").as_deref(),
        Some(session.as_str())
    );
    assert!(arg_value(args, "--fork").is_none());
    let prompt = prompt_position(&frames, "Second").expect("second prompt");
    assert!(
        prompt > starts[1],
        "the input must go to the new process, not the old one"
    );

    let (end, after) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    assert!(!block_ids(&after).is_empty());
    assert!(block_ids(&before).is_disjoint(&block_ids(&after)));
    bench.close().await;
}

#[tokio::test]
async fn failed_instruction_restart_falls_back_to_the_previous_instructions() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("fail-next-start");
    let mut bench = Bench::with_root(
        root,
        &evidence_path("turn"),
        &["--fail-once", marker.to_str().unwrap()],
    );
    let first = bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("First")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (_, before) = bench.until_finished().await;
    bench.expect_awaiting_input().await;
    fs::write(&marker, b"").unwrap();

    let mut input = bench.input("Second");
    input.settings = Some(SettingsChange {
        instructions: Some(preset("CANARY_B")),
        ..SettingsChange::default()
    });
    match bench.transmit(&input).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "instructions_change_failed"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        bench.event().await,
        AdapterEvent::CliRestarted { cli_pid, .. } if cli_pid != first.cli_pid
    ));
    assert!(
        !bench.exec.join("pi-agent/AGENTS.md").exists(),
        "the fallback process must start with the previous (clean) instructions"
    );
    let fallback_text =
        fs::read_to_string(bench.exec.join("canterlot-instructions.md")).unwrap_or_default();
    assert!(
        !fallback_text.contains("CANARY_B"),
        "the fallback must not keep the failed preset: {fallback_text}"
    );

    let frames = bench.log_frames();
    let starts = start_positions(&frames);
    assert_eq!(starts.len(), 3, "start, failed restart and fallback");
    let fallback = frames[starts[2]]["fake_pi_start"]["args"]
        .as_array()
        .unwrap();
    assert_eq!(
        arg_value(fallback, "--session").as_deref(),
        Some(first.native_conversation_id.as_str())
    );
    assert!(
        prompt_position(&frames, "Second").is_none(),
        "the rejected input must not be written to either process"
    );
    // Запасной процесс тоже новый на том же файле.
    assert!(matches!(
        bench.transmit(&bench.input("Third")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (_, after) = bench.until_finished().await;
    assert!(!block_ids(&after).is_empty());
    assert!(block_ids(&before).is_disjoint(&block_ids(&after)));
    bench.close().await;
}

/// Один ход с карточкой разрешения: ввод, карточка, ответ владельца, конец хода.
async fn gated_turn(bench: &mut Bench, input: Transmission) -> String {
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request_id, _, _) = bench.until_request().await;
    assert!(matches!(
        decide(bench, &request_id, allow()).await,
        DecisionOutcome::Applied(_)
    ));
    bench.until_finished().await;
    bench.expect_awaiting_input().await;
    request_id
}

/// Супервизор и хаб помнят id запроса всё исполнение и повтор молча не
/// открывают: новый процесс того же исполнения не должен начинать нумерацию
/// заново, иначе Pi ждёт ответа на карточку, которой никто не увидит.
#[tokio::test]
async fn a_restarted_process_never_reuses_request_ids_of_the_execution() {
    let mut bench = Bench::fixture("gate_ask_allow");
    bench.spec.permission_mode = "ask".into();
    let first = bench.start_ok().await;
    let input = bench.input("Run the gated tool");
    let before = gated_turn(&mut bench, input).await;

    let mut input = bench.input("Run the gated tool");
    input.settings = Some(SettingsChange {
        instructions: Some(preset("CANARY_B")),
        ..SettingsChange::default()
    });
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Accepted(_)
    ));
    assert!(matches!(
        bench.event().await,
        AdapterEvent::CliRestarted { cli_pid, .. } if cli_pid != first.cli_pid
    ));
    let (after, _, _) = bench.until_request().await;
    assert_ne!(before, after);
    // Опоздавший ответ на карточку прежнего процесса не достаётся новому вызову.
    match decide(&mut bench, &before, deny()).await {
        DecisionOutcome::NotApplied(reason) => assert_eq!(reason, "request_not_pending"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        decide(&mut bench, &after, allow()).await,
        DecisionOutcome::Applied(_)
    ));
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    bench.close().await;
}

/// Запасной запуск после проваленного перезапуска — тоже новый процесс того же
/// исполнения.
#[tokio::test]
async fn a_fallback_process_never_reuses_request_ids_of_the_execution() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("fail-next-start");
    let mut bench = Bench::with_root(
        root,
        &evidence_path("gate_ask_allow"),
        &["--fail-once", marker.to_str().unwrap()],
    );
    bench.spec.permission_mode = "ask".into();
    let first = bench.start_ok().await;
    let input = bench.input("Run the gated tool");
    let before = gated_turn(&mut bench, input).await;
    fs::write(&marker, b"").unwrap();

    let mut input = bench.input("Run the gated tool");
    input.settings = Some(SettingsChange {
        instructions: Some(preset("CANARY_B")),
        ..SettingsChange::default()
    });
    match bench.transmit(&input).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "instructions_change_failed"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        bench.event().await,
        AdapterEvent::CliRestarted { cli_pid, .. } if cli_pid != first.cli_pid
    ));
    let input = bench.input("Run the gated tool");
    let after = gated_turn(&mut bench, input).await;
    assert_ne!(before, after);
    bench.close().await;
}

/// Провайдер может повторить id вызова в следующем ходу: карточка и результат
/// второго вызова не должны получить id блоков первого, иначе хаб их отбросит.
#[tokio::test]
async fn a_call_id_repeated_in_the_next_turn_gets_new_blocks() {
    let turn = fs::read_to_string(evidence_path("tool_call")).unwrap();
    let mut bench = Bench::scripted(&format!("{turn}\n{turn}"), &[]);
    bench.start_ok().await;
    let first = bench.turn("Run the tool").await;
    let second = bench.turn("Run the tool").await;
    let kinds = |events: &[AdapterEvent]| {
        events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::BlockStarted { kind, .. } => Some(kind.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(kinds(&second).contains(&BlockKind::ToolCall));
    assert!(kinds(&second).contains(&BlockKind::ToolResult));
    assert_eq!(kinds(&first), kinds(&second));
    let repeated: Vec<Uuid> = block_ids(&first)
        .intersection(&block_ids(&second))
        .copied()
        .collect();
    assert!(repeated.is_empty(), "{repeated:?}");
    bench.close().await;
}

#[tokio::test]
async fn side_restart_resumes_the_side_file_and_a_missing_one_is_reforked() {
    let parent = "/srv/pi-test/parent.jsonl".to_owned();
    let mut bench = Bench::fixture("turn");
    bench.spec.fork = Some(canterlot_worker::adapter::ForkSpec {
        parent_native_id: parent.clone(),
        cut: None,
        side_mcp: true,
    });
    let first = bench.start_ok().await;
    assert!(first.fresh_fork);
    let side = first.native_conversation_id.clone();
    let args = bench.starts().pop().unwrap();
    assert_eq!(arg_value(&args, "--fork").as_deref(), Some(parent.as_str()));
    bench.close().await;

    let mut resume = Bench::fixture("turn");
    resume.data = bench.data.clone();
    resume.exec = bench.exec.clone();
    resume.cfg = bench.cfg.clone();
    resume.adapter = PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone());
    resume.spec.fork = Some(canterlot_worker::adapter::ForkSpec {
        parent_native_id: parent.clone(),
        cut: None,
        side_mcp: true,
    });
    resume.spec.native_conversation_id = Some(side.clone());
    let started = resume.start_ok().await;
    assert!(!started.fresh_fork);
    assert_eq!(started.native_conversation_id, side);
    let args = bench.starts().pop().unwrap();
    assert_eq!(
        arg_value(&args, "--session").as_deref(),
        Some(side.as_str())
    );
    assert!(arg_value(&args, "--fork").is_none());
    resume.close().await;

    let mut refork = Bench::fixture("turn");
    refork.data = bench.data.clone();
    refork.exec = bench.exec.clone();
    refork.cfg = bench.cfg.clone();
    refork.adapter = PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone());
    refork.spec.fork = Some(canterlot_worker::adapter::ForkSpec {
        parent_native_id: parent.clone(),
        cut: None,
        side_mcp: true,
    });
    refork.spec.native_conversation_id = Some("/srv/pi-test/missing-side.jsonl".into());
    let started = refork.start_ok().await;
    assert!(started.fresh_fork);
    assert_ne!(
        started.native_conversation_id,
        "/srv/pi-test/missing-side.jsonl"
    );
    let args = bench.starts().pop().unwrap();
    assert_eq!(arg_value(&args, "--fork").as_deref(), Some(parent.as_str()));
    assert!(arg_value(&args, "--session").is_none());
    refork.close().await;
}

/// Неподдержанную границу ветки отвергаем до запуска CLI и любых побочных действий,
/// а не подменяем её полной копией истории.
async fn assert_pi_cut_is_rejected(cut: Option<String>, resumed: bool, side_mcp: bool) {
    let mut bench = Bench::fixture("turn");
    let parent = bench.data.join("parent-session.jsonl");
    fs::write(&parent, "parent session canary\n").unwrap();
    let child = bench.data.join("child-session.jsonl");
    if resumed {
        fs::write(&child, "child session canary\n").unwrap();
    }
    bench.spec.fork = Some(canterlot_worker::adapter::ForkSpec {
        parent_native_id: parent.to_string_lossy().into_owned(),
        cut,
        side_mcp,
    });
    bench.spec.native_conversation_id = resumed.then(|| child.to_string_lossy().into_owned());
    let error = bench
        .start()
        .await
        .expect_err("a branch cut must be rejected");
    assert!(matches!(error, AdapterError::ForkFailed), "{error:?}");
    assert!(
        bench.log_frames().is_empty(),
        "CLI must not start: {:?}",
        bench.log_frames()
    );
    assert!(bench.starts().is_empty(), "no fork or full copy may start");
    assert_eq!(
        fs::read_dir(&bench.exec).unwrap().count(),
        0,
        "adapter wrote execution files before rejecting the cut"
    );
    assert_eq!(
        fs::read_to_string(&parent).unwrap(),
        "parent session canary\n"
    );
    if resumed {
        assert_eq!(
            fs::read_to_string(&child).unwrap(),
            "child session canary\n"
        );
    } else {
        assert!(!child.exists());
    }
}

#[tokio::test]
async fn fresh_pi_fork_with_any_cut_is_rejected_before_effects() {
    for cut in [Some("parent-turn".to_owned()), Some(String::new())] {
        for side_mcp in [false, true] {
            assert_pi_cut_is_rejected(cut.clone(), false, side_mcp).await;
        }
    }
}

#[tokio::test]
async fn resumed_pi_fork_with_any_cut_is_rejected_before_effects() {
    for cut in [Some("parent-turn".to_owned()), Some(String::new())] {
        for side_mcp in [false, true] {
            assert_pi_cut_is_rejected(cut.clone(), true, side_mcp).await;
        }
    }
}

#[tokio::test]
async fn side_chat_start_is_read_only_isolated_and_no_approve() {
    let mut bench = Bench::fixture("turn");
    bench.spec.permission_mode = "read_only".into();
    bench.spec.instructions = preset("SIDE_CANARY");
    bench.spec.fork = Some(canterlot_worker::adapter::ForkSpec {
        parent_native_id: "/srv/pi-test/parent.jsonl".into(),
        cut: None,
        side_mcp: true,
    });
    bench.start_ok().await;
    let args = bench.starts().pop().unwrap();
    assert!(arg_value(&args, "--no-approve").is_some());
    let instructions = fs::read_to_string(bench.exec.join("canterlot-instructions.md")).unwrap();
    assert!(instructions.contains("SIDE_CANARY"), "{instructions}");
    assert!(
        !instructions.contains("CANTERLOT-DIL-GUIDANCE"),
        "a side chat never gets the DIL hint: {instructions}"
    );
    assert!(!bench.exec.join("pi-agent/AGENTS.md").exists());
    let control: Value =
        serde_json::from_slice(&fs::read(bench.exec.join("pi-control.json")).unwrap()).unwrap();
    assert_eq!(control["mode"], "read_only");
    assert_eq!(control["isolated"], true);
    assert_eq!(control["mcp_allowed"], json!(["mcp__canterlot"]));
    assert!(
        control["free_tools"]
            .to_string()
            .contains("mcp__canterlot__"),
        "{}",
        control["free_tools"]
    );
    bench.close().await;
}

/// Один ответ каталога из насоса адаптера: насос и ручка продвигаются
/// одновременно под общим сроком, без кругов со сном и без чтения часов.
async fn catalog_reply(
    bench: &mut Bench,
    handle: &mut canterlot_worker::adapter::SessionCatalogHandle,
) -> canterlot_proto::worker::v1::SessionCatalogReply {
    use std::future::poll_fn;
    tokio::time::timeout(WAIT, async {
        loop {
            tokio::select! {
                _ = poll_fn(|cx| handle.poll_ready(cx)) => {
                    if let Some(reply) = handle.try_take() {
                        return reply;
                    }
                }
                _ = bench.adapter.next_event() => {}
            }
        }
    })
    .await
    .expect("live catalog reply timed out")
}

fn catalog_request(bench: &Bench) -> RequestSessionCatalog {
    RequestSessionCatalog {
        request_id: Uuid::now_v7().to_string(),
        conversation_id: Uuid::now_v7().to_string(),
        execution_id: bench.spec.execution_id.to_string(),
        execution_generation: bench.spec.generation,
        harness: "pi".into(),
    }
}

#[tokio::test]
async fn live_catalog_lists_project_skills_without_prompting() {
    for version in ["1.10.0", "1.11.0"] {
        check_live_catalog(version).await;
    }
}

async fn check_live_catalog(version: &str) {
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let skill_dir = work.join(".pi/skills/review");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(skill_dir.join("SKILL.md"), b"synthetic skill body\n").unwrap();
    let response = json!({
        "type": "response",
        "command": "get_commands",
        "success": true,
        "data": {"commands": [
            {"name": "skill:review", "description": "synthetic project skill",
             "source": "skill",
             "sourceInfo": {"path": skill_dir.join("SKILL.md"), "source": "auto",
                 "scope": "project", "origin": "top-level",
                 "baseDir": work.join(".pi")}},
            {"name": "skill:personal", "description": "synthetic user skill",
             "source": "skill",
             "sourceInfo": {"path": "/synthetic/agent/skills/personal/SKILL.md",
                 "source": "auto", "scope": "user", "origin": "top-level",
                 "baseDir": "/synthetic/agent"}},
        ]},
    });
    let script = format!("> {}\n{}\n", json!({"type": "get_commands"}), response);
    let script_path = root.path().join("script.jsonl");
    fs::write(&script_path, script).unwrap();
    let mut bench = Bench::with_root(root, &script_path, &[]);
    // Каталог доказан только для точной версии пакета живого процесса.
    fs::write(
        bench._root.path().join("pi-package/package.json"),
        json!({"name": "@earendil-works/pi-coding-agent", "version": version}).to_string(),
    )
    .unwrap();
    bench.adapter = PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone())
    .with_env(vec![("HOME".into(), bench.home.clone().into_os_string())])
    .with_catalog_timeout(Duration::from_secs(5));
    bench.start_ok().await;

    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request.clone());
    // Второй запрос, пока первый в полёте, — занятость, а не второй кадр в Pi.
    let second = catalog_request(&bench);
    let mut second_handle = bench.adapter.request_session_catalog(second.clone());
    let second_reply = second_handle
        .try_take()
        .expect("second catalog request answered at once");
    assert_eq!(second_reply.status, SessionCatalogStatus::Busy as i32);
    assert_eq!(second_reply.request.as_ref(), Some(&second));

    let reply = catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
    assert_eq!(reply.request.as_ref(), Some(&request));
    assert_eq!(reply.entries.len(), 1);
    assert_eq!(reply.entries[0].name, "review");
    assert_eq!(
        reply.entries[0].kind,
        SessionCatalogEntryKind::PiProjectSkill as i32
    );
    let log = fs::read_to_string(&bench.log).unwrap_or_default();
    assert!(
        log.contains("get_commands"),
        "one live read goes to pi: {log}"
    );
    assert!(
        !log.contains("\"prompt\""),
        "catalog read must never prompt: {log}"
    );
    bench.close().await;
}

#[tokio::test]
async fn live_catalog_expired_request_releases_the_slot_for_the_next() {
    let root = TempDir::new().unwrap();
    let script = format!(
        "> {}\n{}\n",
        json!({"type": "get_commands"}),
        json!({
            "type": "response", "command": "get_commands", "success": true,
            "data": {"commands": []},
        })
    );
    let script_path = root.path().join("script.jsonl");
    fs::write(&script_path, script).unwrap();
    let mut bench = Bench::with_root(root, &script_path, &[]);
    fs::write(
        bench._root.path().join("pi-package/package.json"),
        json!({"name": "@earendil-works/pi-coding-agent", "version": "1.10.0"}).to_string(),
    )
    .unwrap();
    bench.adapter = PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone())
    .with_env(vec![("HOME".into(), bench.home.clone().into_os_string())])
    .with_catalog_timeout(Duration::ZERO);
    bench.start_ok().await;

    let first = catalog_request(&bench);
    let mut first_handle = bench.adapter.request_session_catalog(first.clone());
    // Срок первого запроса уже вышел к следующему явному открытию: место
    // занимает второй, а не вечная занятость до кадра Pi.
    let second = catalog_request(&bench);
    let mut second_handle = bench.adapter.request_session_catalog(second.clone());
    let refusal = first_handle.try_take().expect("expired request answered");
    assert_eq!(refusal.status, SessionCatalogStatus::Busy as i32);
    assert_eq!(refusal.request.as_ref(), Some(&first));
    assert!(
        second_handle.try_take().is_none(),
        "a still valid slot belongs to the new request"
    );
    drop(second_handle);
    bench.close().await;
}

#[tokio::test]
async fn live_catalog_is_unavailable_on_unverified_version() {
    // Стенд пишет пакет версии 1.7.0: каталог на нём не доказан и кадр в Pi
    // не уходит вовсе.
    let script = format!(
        "> {}\n{}\n",
        json!({"type": "get_commands"}),
        json!({
            "type": "response", "command": "get_commands", "success": true,
            "data": {"commands": []},
        })
    );
    let mut bench = Bench::scripted(&script, &[]);
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request.clone());
    let reply = handle
        .try_take()
        .expect("unverified version answered at once");
    assert_eq!(reply.status, SessionCatalogStatus::Unavailable as i32);
    assert_eq!(reply.request.as_ref(), Some(&request));
    let log = fs::read_to_string(&bench.log).unwrap_or_default();
    assert!(
        !log.contains("get_commands"),
        "no catalog frame on an unverified version: {log}"
    );
    bench.close().await;
}

#[path = "pi_adapter/go_profile.rs"]
mod go_profile;

mod native_receiver;
