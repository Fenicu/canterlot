#![forbid(unsafe_code)]

//! Адаптер Pi на двойнике `fake-pi` (L1): настоящий процесс, RPC по stdin/stdout
//! и записанные кадры этапа 0. Сценарии герметичны: каталог агента и сессии во
//! временном каталоге, провайдер не нужен.

use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use canterlot_worker::{
    adapter::{
        Adapter, AdapterError, AdapterEvent, CloseMode, CompactOutcome, DecisionOutcome,
        InstructionMode, InstructionSpec, InterruptOutcome, Phase, RunEnd, SettingsChange,
        StartSpec, Started, SteerOutcome, Transmission, TransmitOutcome,
        pi::{PiAdapter, events::evidence_path},
    },
    config::PiConfig,
    containment::TreeContainment,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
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

struct Bench {
    _root: TempDir,
    data: PathBuf,
    exec: PathBuf,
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

    fn with_root(root: TempDir, script: &Path, flags: &[&str]) -> Self {
        let data = root.path().join("data");
        let exec = data.join("executions/one");
        let work = root.path().join("work");
        let owner = root.path().join("owner");
        let package = root.path().join("pi-package");
        for dir in [&exec, &work, &owner, &package] {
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
        let adapter = PiAdapter::new(cfg.clone(), exec.clone(), Duration::from_secs(10))
            .with_ready_wait(WAIT)
            .with_data_dir(data.clone());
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
            disable_claude_auto_memory: false,
            fork: None,
        };
        Self {
            _root: root,
            data,
            exec,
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

async fn decide(bench: &mut Bench, request_id: &str, decision: DecisionPayload) -> DecisionOutcome {
    tokio::time::timeout(WAIT, bench.adapter.deliver_decision(request_id, &decision))
        .await
        .expect("decision must finish")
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
    let (request_id, payload, _) = bench.until_request().await;
    assert_eq!(payload["tool_name"], "bash");
    assert_eq!(payload["command"], "printf GATE_ALLOW");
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
        AdapterEvent::BlockFinal { summary: Some(summary), .. } if summary == "bash: failed"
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
async fn start_new_session_reports_session_file_as_native_id() {
    let mut bench = Bench::fixture("turn");
    let started = bench.start_ok().await;
    let path = PathBuf::from(&started.native_conversation_id);
    assert!(path.is_file(), "{}", path.display());
    assert!(path.starts_with(bench.data.join("pi-sessions")));
    assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("jsonl"));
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
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Failed);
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
async fn compact_nothing_to_compact_is_failed() {
    let mut bench = Bench::new(&evidence_path("compaction"), &["--compact-refused"]);
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Failed
    );
    bench.close().await;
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
