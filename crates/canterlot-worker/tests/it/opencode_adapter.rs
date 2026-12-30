#![forbid(unsafe_code)]

//! Адаптер OpenCode на двойнике `fake-opencode` (L1): настоящий процесс, HTTP и SSE.
//! Сценарии собраны из записей этапа 0.

use canterlot_proto::requests::{AnswerValue, DecisionPayload, PermissionBehavior};
use canterlot_proto::worker::v1::{
    RequestSessionCatalog, SessionCatalogEntryKind, SessionCatalogStatus,
};
use canterlot_worker::{
    adapter::{
        Adapter, AdapterError, AdapterEvent, AgentCallResult, BlockKind, CloseMode, CompactOutcome,
        DecisionOutcome, ForkSpec, InstructionMode, InstructionSpec, InterruptOutcome, LimitFact,
        LimitWindow, Phase, RunEnd, SessionCatalogHandle, SettingsChange, StartSpec, Started,
        SteerOutcome, Transmission, TransmitOutcome,
        opencode::{
            DiscoverError, OpenCodeAdapter,
            catalog::ModelEntry,
            catalog_probe, discover, discover_with_cache, discover_within,
            go_profile::GoProfileBinding,
            go_warmup::GoOpenCodeLease,
            input::READ_ONLY_EXIT_NOTE,
            permissions::PermissionMode,
            process::DataLayout,
            remember_go,
            replay::{Gather, Reply, Script, Step, evidence_path},
        },
    },
    config::OpenCodeConfig,
    containment::TreeContainment,
    go_profiles::GoProfiles,
};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt as _, path::PathBuf, time::Duration};
use uuid::Uuid;

use crate::opencode;
use opencode::{Fake, find, find_exact, path_of};

/// Срок стенда покрывает сроки самого адаптера: строка готовности ждёт до 20 с,
/// доказательство MCP дольше. Срок короче их ронял бы здоровый старт под нагрузкой.
const WAIT: Duration = Duration::from_secs(60);

fn instructions(mode: InstructionMode, text: &str) -> InstructionSpec {
    InstructionSpec {
        mode,
        text: text.into(),
        preset_id: None,
        revision: 0,
        title: String::new(),
    }
}

struct Bench {
    fake: Fake,
    adapter: OpenCodeAdapter,
    group: TreeContainment,
    spec: StartSpec,
    exec_dir: PathBuf,
}

impl Bench {
    fn new(script: Script) -> Self {
        Self::with_config(script, |_| {})
    }

    fn with_config(script: Script, change: impl FnOnce(&mut OpenCodeConfig)) -> Self {
        Self::with_deadline(script, Duration::from_secs(10), change)
    }

    /// Срок передачи как у настоящего супервизора (10 с): короткий срок под нагрузкой
    /// превращал бы обычную задержку в `Undetermined`.
    fn with_deadline(
        script: Script,
        deadline: Duration,
        change: impl FnOnce(&mut OpenCodeConfig),
    ) -> Self {
        Self::with_timeouts(script, deadline, Duration::from_secs(10), change)
    }

    fn with_catalog_timeout(script: Script, timeout: Duration) -> Self {
        Self::with_timeouts(script, Duration::from_secs(10), timeout, |_| {})
    }

    fn with_timeouts(
        script: Script,
        deadline: Duration,
        catalog_timeout: Duration,
        change: impl FnOnce(&mut OpenCodeConfig),
    ) -> Self {
        let fake = Fake::new(script);
        let exec_dir = fake.dir.path().join("data/executions/one");
        std::fs::create_dir_all(&exec_dir).unwrap();
        let mut cfg = OpenCodeConfig {
            executable: fake.exe.clone(),
            owner_config: Some(fake.dir.path().join("owner-config")),
            ..Default::default()
        };
        change(&mut cfg);
        let adapter = OpenCodeAdapter::new(cfg, exec_dir.clone(), deadline)
            .with_relay_executable(PathBuf::from("/opt/relay"))
            .with_catalog_timeout(catalog_timeout);
        let spec = StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 1,
            workdir: opencode::workdir(&fake),
            native_conversation_id: None,
            profile: "opencode".into(),
            model: "fake/fake-1".into(),
            effort: "high".into(),
            permission_mode: "bypass".into(),
            instructions: instructions(InstructionMode::Owner, ""),
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        };
        Self {
            fake,
            adapter,
            group: TreeContainment::new().unwrap(),
            spec,
            exec_dir,
        }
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

    async fn raw_event(&mut self) -> AdapterEvent {
        tokio::time::timeout(WAIT, self.adapter.next_event())
            .await
            .expect("adapter event")
    }

    /// Снимок MCP приходит сам при старте и после смены статуса: сценарии ниже,
    /// которым он не нужен, его пропускают.
    async fn event(&mut self) -> AdapterEvent {
        loop {
            let event = self.raw_event().await;
            if !matches!(event, AdapterEvent::McpServers { .. }) {
                return event;
            }
        }
    }

    async fn close(&mut self, mode: CloseMode) {
        tokio::time::timeout(WAIT, self.adapter.close(mode, &self.group))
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

    async fn accepted(&mut self, input: &Transmission) {
        match self.transmit(input).await {
            TransmitOutcome::Accepted(proof) => {
                assert_eq!(proof.command_id, input.command_id);
                assert_eq!(proof.kind, "opencode_inbox_admitted");
            }
            other => panic!("{other:?}"),
        }
    }

    async fn until_finished(&mut self, command: Uuid) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        loop {
            let event = self.event().await;
            let done = matches!(
                &event,
                AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == command
            );
            events.push(event);
            if done {
                return events;
            }
        }
    }

    fn env(&self, key: &str) -> Option<String> {
        self.fake.boot()["env"][key].as_str().map(str::to_owned)
    }

    /// События до открытия запроса: сам запрос последним.
    async fn until_request(&mut self) -> (String, Value, Vec<AdapterEvent>) {
        let mut events = Vec::new();
        loop {
            let event = self.event().await;
            if let AdapterEvent::RequestOpened {
                request_id,
                payload,
                ..
            } = &event
            {
                let opened = (request_id.clone(), payload.clone());
                events.push(event);
                return (opened.0, opened.1, events);
            }
            events.push(event);
        }
    }

    async fn deliver(&mut self, request: &str, decision: &DecisionPayload) -> DecisionOutcome {
        tokio::time::timeout(WAIT, self.adapter.deliver_decision(request, decision))
            .await
            .expect("decision must finish")
    }

    fn replies(&self) -> Vec<Value> {
        self.fake
            .requests()
            .into_iter()
            .filter(|request| path_of(request).ends_with("/reply"))
            .collect()
    }
}

/// Отказы адаптер шлёт в фоне, после события. Проверка «отказа не было» сразу после
/// события прошла бы и с отказом в пути: сначала даём ему дойти до двойника.
async fn refusals_settle() {
    tokio::time::sleep(Duration::from_millis(500)).await;
}

trait Applied {
    fn is_applied(&self) -> bool;
}

impl Applied for DecisionOutcome {
    fn is_applied(&self) -> bool {
        matches!(self, DecisionOutcome::Applied(_))
    }
}

fn allow() -> DecisionPayload {
    DecisionPayload::Permission {
        behavior: PermissionBehavior::Allow,
        message: None,
    }
}

fn deny(message: Option<&str>) -> DecisionPayload {
    DecisionPayload::Permission {
        behavior: PermissionBehavior::Deny,
        message: message.map(str::to_owned),
    }
}

/// Первый ход записи: запрос разрешения и ответ, повторы отказа сняты.
fn permission_turn() -> Script {
    Script::from_capture("permissions", None)
        .first_run()
        .without_replies(404)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

fn ready() -> Script {
    Script::from_capture("start_stream", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
}

/// Запись `resume`: два хода подряд в одном процессе.
fn two_turns() -> Script {
    let mut script = Script::from_capture("resume", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models();
    let third = script
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .nth(2)
        .map(|(index, _)| index)
        .unwrap();
    script.steps.truncate(third);
    script.with_recorded_agents()
}

fn tools() -> Script {
    Script::from_capture("tools", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

struct Call {
    tool: String,
    approved_by: Option<String>,
}

fn calls(events: &[AdapterEvent]) -> Vec<Call> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                tool_name,
                approved_by,
                ..
            } => Some(Call {
                tool: tool_name.clone().unwrap_or_default(),
                approved_by: approved_by.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn result_marks(events: &[AdapterEvent]) -> Vec<Option<String>> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolResult,
                approved_by,
                ..
            } => Some(approved_by.clone()),
            _ => None,
        })
        .collect()
}

fn session_of(script: &Script) -> String {
    script
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Expect { reply, .. } => reply
                .body
                .as_ref()?
                .pointer("/data/id")?
                .as_str()
                .map(str::to_owned),
            _ => None,
        })
        .unwrap()
}

/// Сценарий с записанным началом вызова: шаг, вход и запрос разрешения.
fn tool_prefix(script: &Script) -> Vec<Value> {
    let events: Vec<Value> = script
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Emit { events } => Some(events.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let position = events
        .iter()
        .position(|event| event["type"] == "session.tool.called")
        .unwrap();
    events[..=position].to_vec()
}

fn tool_events(script: &Script, kinds: &[&str]) -> Vec<Value> {
    script
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Emit { events } => Some(events.clone()),
            _ => None,
        })
        .flatten()
        .filter(|event| kinds.contains(&event["type"].as_str().unwrap_or_default()))
        .collect()
}

// Шаги записи до первого `tool.called`, дальше события подаёт тест.
fn replace_events_after_prompt(script: &mut Script, events: Vec<Step>) {
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    script.steps.truncate(position + 1);
    script.steps.extend(events);
}

/// Конец хода из записи: успех или отказ с телом ошибки.
fn end_of_turn(session: &str, error: Option<Value>) -> Value {
    match error {
        Some(error) => json!({"type": "session.execution.failed",
            "data": {"sessionID": session, "error": error}}),
        None => finish(session),
    }
}

enum TurnEnd {
    /// Ход не принят: конца нет.
    Rejected,
    Succeeded,
    Failed(Value),
}

/// Ходы подряд на одном стенде: ответы и концы идут по порядку вводов.
/// Ответа нет — обычный приём с живым id ввода; заданный ответ уходит как есть,
/// без подстановки: так проверяются чужие id и отказы.
/// Обычный приём: двойник отвечает живым id ввода.
fn live_reply(recorded: &str) -> Reply {
    Reply {
        body: Some(json!({"data": {"id": recorded}})),
        ..Default::default()
    }
}

fn turns_script(cases: Vec<(Option<Reply>, TurnEnd)>) -> Script {
    let template = ready();
    let path = template
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Expect { method, path, .. } if method == "POST" && path.ends_with("/prompt") => {
                Some(path.clone())
            }
            _ => None,
        })
        .unwrap();
    let session = session_of(&template);
    let mut script = session_only();
    for (n, (reply, end)) in cases.into_iter().enumerate() {
        let recorded = format!("msg_clone{n:03}");
        // Привязка клона к живому id нужна и заданному ответу: конец хода ссылается
        // на клон, а подстановка берёт живой id из тела запроса.
        let bind = [(recorded.clone(), "/id".to_owned())].into_iter().collect();
        let reply = match reply {
            Some(reply) => reply,
            None => live_reply(&recorded),
        };
        script.steps.push(Step::Expect {
            method: "POST".into(),
            path: path.clone(),
            reply,
            bind,
        });
        let end = match end {
            TurnEnd::Rejected => None,
            TurnEnd::Succeeded => Some(finish(&session)),
            TurnEnd::Failed(error) => Some(end_of_turn(&session, Some(error))),
        };
        if let Some(end) = end {
            script.steps.push(Step::Emit {
                events: vec![
                    json!({"type": "session.inbox.enqueued",
                        "data": {"inboxID": recorded, "sessionID": session}}),
                    json!({"type": "session.inbox.delivered",
                        "data": {"inboxID": recorded, "sessionID": session}}),
                    json!({"type": "session.execution.started",
                        "data": {"sessionID": session}}),
                    end,
                ],
            });
        }
    }
    script
}

/// Стенд с ходами подряд: один запуск сервера на все случаи таблицы.
fn bench_with_turns(cases: Vec<(Option<Reply>, TurnEnd)>) -> Bench {
    Bench::new(turns_script(cases))
}

impl Bench {
    /// Запросы двойника после отметки: утверждения случая видят только свой срез журнала.
    fn since(&self, mark: usize) -> Vec<Value> {
        self.fake.requests().into_iter().skip(mark).collect()
    }
}

fn finish(session: &str) -> Value {
    json!({"type": "session.execution.succeeded", "data": {"sessionID": session}})
}

fn reply_204() -> Reply {
    Reply {
        status: 204,
        ..Default::default()
    }
}

// ВРЕМЕННО: минимальный прерывающийся ход.

fn text_of(events: &[AdapterEvent], kind: &str) -> Vec<String> {
    let ids: Vec<Uuid> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: found,
                ..
            } if format!("{found:?}") == kind => Some(*block_id),
            _ => None,
        })
        .collect();
    ids.iter()
        .filter_map(|id| {
            events.iter().find_map(|event| match event {
                AdapterEvent::BlockFinal { block_id, text, .. } if block_id == id => {
                    Some(text.clone())
                }
                _ => None,
            })
        })
        .collect()
}

fn set_prompt_reply(script: &mut Script, change: impl FnOnce(&mut Reply)) {
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    let Step::Expect { reply, .. } = &mut script.steps[position] else {
        unreachable!();
    };
    change(reply);
}

/// Без `/prompt`: запись дальше шага создания сессии не нужна.
fn session_only() -> Script {
    let mut script = ready();
    script.steps.truncate(
        script
            .steps
            .iter()
            .position(|step| step.expected_path().is_some())
            .unwrap()
            + 1,
    );
    script
}

fn last_boot_config(bench: &Bench) -> Value {
    let boot = bench
        .fake
        .entries()
        .into_iter()
        .rfind(|entry| entry["boot"] == true)
        .expect("boot");
    serde_json::from_str(boot["env"]["OPENCODE_CONFIG_CONTENT"].as_str().unwrap()).unwrap()
}

fn instruction_paths(config: &Value) -> Vec<String> {
    config["instructions"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn has_instruction(config: &Value, suffix: &str) -> bool {
    instruction_paths(config)
        .iter()
        .any(|path| path.ends_with(suffix))
}

/// Положительный путь OpenCode: ненулевая ревизия пишет отдельный файл инструкции,
/// попадает в фактическую конфигурацию запуска и подтверждается после старта.
#[tokio::test]
async fn inline_guidance_revision_is_acked_after_start() {
    let mut bench = Bench::new(session_only());
    bench.spec.inline_suggestion_revision = 9;
    bench.start_ok().await;
    assert_eq!(bench.adapter.inline_suggestion_revision(), 9);
    let config = last_boot_config(&bench);
    assert!(has_instruction(&config, "dil-guidance.md"), "{config}");
    assert!(
        has_instruction(&config, "inline-next-guidance.md"),
        "{config}"
    );
    let guidance = std::fs::read_to_string(bench.exec_dir.join("inline-next-guidance.md"))
        .expect("inline guidance file");
    assert!(
        guidance.contains("<<<CANTERLOT-INLINE-NEXT>>>"),
        "{guidance}"
    );
    bench.close(CloseMode::Graceful).await;
}

/// Возобновление не подтверждает подсказку и не подкладывает новую
/// инструкцию в фактическое окружение запуска; DIL остаётся. Форк идёт тем
/// же путём `inject_inline = false`, его фактическую конфигурацию проверяет
/// unit-тест `launch_env_injects_inline_only_when_requested`.
#[tokio::test]
async fn resume_does_not_inject_the_inline_guidance() {
    let (script, session) = resumable(ready());
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(session);
    bench.spec.inline_suggestion_revision = 9;
    bench.start_ok().await;
    assert_eq!(bench.adapter.inline_suggestion_revision(), 0);
    let config = last_boot_config(&bench);
    assert!(has_instruction(&config, "dil-guidance.md"), "{config}");
    assert!(
        !has_instruction(&config, "inline-next-guidance.md"),
        "{config}"
    );
    assert!(!bench.exec_dir.join("inline-next-guidance.md").exists());
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn start_path_runs_in_the_recorded_order() {
    let mut bench = Bench::new(session_only());
    let started = bench.start_ok().await;
    assert!(started.native_conversation_id.starts_with("ses_"));
    assert_eq!(
        started.native_conversation_id.len(),
        "ses_".len() + 32,
        "{}",
        started.native_conversation_id
    );
    assert_eq!(bench.fake.pids(), vec![started.cli_pid]);
    assert!(started.cli_start_ticks > 0);
    let requests = bench.fake.requests();
    assert_eq!(
        path_of(&requests[0]),
        "/api/event",
        "SSE first: {requests:?}"
    );
    assert!(requests.iter().all(|request| request["authorized"] == true));
    let position = |tail: &str| {
        requests
            .iter()
            .position(|request| path_of(request) == tail)
            .unwrap_or_else(|| panic!("{tail}: {requests:?}"))
    };
    assert!(position("/api/info") < position("/api/session"));
    assert!(position("/api/session") < position("/api/mcp"));
    assert!(position("/api/mcp") < position("/api/agent"));
    let create = find(&requests, "POST", "/api/session").unwrap();
    assert_eq!(create["body"]["id"], started.native_conversation_id);
    assert!(
        create["body"]["title"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
    );
    assert_eq!(
        create["body"]["location"]["directory"],
        bench.spec.workdir.to_str().unwrap()
    );
    assert_eq!(
        create["body"]["model"],
        json!({"id": "fake-1", "providerID": "fake", "variant": "high"})
    );
    assert_eq!(
        create["body"]["permissions"],
        json!([{"action": "*", "resource": "*", "effect": "allow"}])
    );
    assert_eq!(
        Value::from(bench.fake.boot()["cwd"].as_str().unwrap()),
        Value::from(bench.spec.workdir.to_str().unwrap())
    );
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn server_gets_its_own_data_and_the_canterlot_layer() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    let data = bench.fake.dir.path().join("data/opencode");
    assert_eq!(bench.fake.boot()["password_set"], true);
    assert_eq!(
        bench.env("XDG_DATA_HOME").unwrap(),
        data.join("data").to_str().unwrap()
    );
    assert_eq!(
        bench.env("XDG_STATE_HOME").unwrap(),
        data.join("state").to_str().unwrap()
    );
    assert_eq!(
        bench.env("XDG_CACHE_HOME").unwrap(),
        data.join("cache").to_str().unwrap()
    );
    assert_eq!(
        bench.env("TMPDIR").unwrap(),
        bench.exec_dir.join("tmp").to_str().unwrap()
    );
    assert_eq!(
        bench.env("OPENCODE_DISABLE_AUTOUPDATE").as_deref(),
        Some("1")
    );
    assert_eq!(bench.env("OPENCODE_CONFIG_DIR"), None);
    let content: Value =
        serde_json::from_str(&bench.env("OPENCODE_CONFIG_CONTENT").unwrap()).unwrap();
    assert_eq!(content["update"], "disable");
    assert_eq!(content["share"], "disabled");
    assert_eq!(content["snapshots"], false);
    assert_eq!(content["experimental"]["todo"], true);
    let server = &content["mcp"]["servers"]["canterlot"];
    assert_eq!(server["type"], "local");
    assert_eq!(server["codemode"], false);
    assert_eq!(
        server["command"],
        json!([
            "/opt/relay",
            "mcp-relay",
            "--socket",
            bench.exec_dir.join("mcp.sock").to_str().unwrap()
        ])
    );
    bench.close(CloseMode::Graceful).await;
}

// С 2.4.1 слой выключает плагины, которые дают лишний ход в форке и паузу цели.
#[tokio::test]
async fn execution_layer_suppresses_side_effect_plugins_on_verified_versions() {
    let mut script = ready();
    script.version = "opencode v2.4.6".into();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.4.6", "pid": "$PID"})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let content: Value =
        serde_json::from_str(&bench.env("OPENCODE_CONFIG_CONTENT").unwrap()).unwrap();
    assert_eq!(
        content["plugins"],
        json!(["-opencode.fork-notice", "-opencode.goal"])
    );
    assert_eq!(content["experimental"], json!({"todo": true}));
    assert_eq!(content["mcp"]["servers"]["canterlot"]["codemode"], false);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn execution_layer_guards_cross_session_on_2_6() {
    let mut script = session_only();
    script.version = "opencode v2.6.0".into();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.6.0", "pid": "$PID"})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/openapi.json",
        vec![Reply {
            body: Some(json!({"openapi": "2.6.0"})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let content: Value =
        serde_json::from_str(&bench.env("OPENCODE_CONFIG_CONTENT").unwrap()).unwrap();
    assert_eq!(
        content["plugins"],
        json!([
            "-opencode.fork-notice",
            "-opencode.goal",
            "-opencode.tool.cross-session"
        ])
    );
    assert_eq!(
        content["experimental"],
        json!({"todo": true, "subagent_depth": 1})
    );
    assert!(content["experimental"].get("session_tools").is_none());
    assert_eq!(content["mcp"]["servers"]["canterlot"]["codemode"], false);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn execution_layer_guards_cross_session_on_untested_newer() {
    let mut script = session_only();
    script.version = "opencode v2.7.0".into();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.7.0", "pid": "$PID"})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/openapi.json",
        vec![Reply {
            body: Some(json!({"openapi": "2.7.0"})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let content: Value =
        serde_json::from_str(&bench.env("OPENCODE_CONFIG_CONTENT").unwrap()).unwrap();
    assert_eq!(
        content["plugins"],
        json!([
            "-opencode.fork-notice",
            "-opencode.goal",
            "-opencode.tool.cross-session"
        ])
    );
    assert_eq!(
        content["experimental"],
        json!({"todo": true, "subagent_depth": 1})
    );
    assert!(content["experimental"].get("session_tools").is_none());
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn preset_text_goes_to_the_execution_config_dir() {
    let mut bench = Bench::new(session_only());
    bench.spec.instructions = instructions(InstructionMode::Preset, "Отвечай кратко");
    bench.start_ok().await;
    let dir = bench.exec_dir.join("opencode-config");
    assert_eq!(
        bench.env("OPENCODE_CONFIG_DIR").unwrap(),
        dir.to_str().unwrap()
    );
    assert_eq!(
        bench.env("OPENCODE_DISABLE_CLAUDE_CODE").as_deref(),
        Some("1")
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(),
        "Отвечай кратко"
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn clean_mode_replaces_the_config_dir_with_an_empty_one() {
    let mut bench = Bench::new(session_only());
    bench.spec.instructions = instructions(InstructionMode::Clean, "");
    bench.start_ok().await;
    let dir = bench.exec_dir.join("opencode-config");
    assert_eq!(
        bench.env("OPENCODE_CONFIG_DIR").unwrap(),
        dir.to_str().unwrap()
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    bench.close(CloseMode::Graceful).await;
}

fn owner_config(bench: &Bench) -> PathBuf {
    let owner = bench.fake.dir.path().join("owner-config");
    std::fs::create_dir_all(owner.join("plugins")).unwrap();
    std::fs::write(owner.join("opencode.json"), "{}").unwrap();
    std::fs::write(owner.join("opencode.jsonc"), "{}").unwrap();
    std::fs::write(owner.join("AGENTS.md"), "инструкции владельца").unwrap();
    owner
}

// Настройки, вход и плагины владельца остаются, его инструкции нет: оба файла конфигурации
// читаются только из каталога, `OPENCODE_CONFIG` принял бы один.
#[tokio::test]
async fn clean_mode_links_the_owner_config_without_his_instructions() {
    let mut bench = Bench::new(session_only());
    let owner = owner_config(&bench);
    bench.spec.instructions = instructions(InstructionMode::Clean, "");
    bench.start_ok().await;
    let dir = bench.exec_dir.join("opencode-config");
    for name in ["opencode.json", "opencode.jsonc", "plugins"] {
        assert_eq!(
            std::fs::read_link(dir.join(name)).unwrap(),
            owner.join(name),
            "{name}"
        );
    }
    assert!(!dir.join("AGENTS.md").exists());
    assert_eq!(bench.env("OPENCODE_CONFIG"), None);
    bench.close(CloseMode::Graceful).await;
}

fn preset(text: &str, revision: u64) -> InstructionSpec {
    InstructionSpec {
        mode: InstructionMode::Preset,
        text: text.into(),
        preset_id: Some(Uuid::from_u128(7)),
        revision,
        title: "Пресет".into(),
    }
}

fn instructions_change(next: InstructionSpec) -> SettingsChange {
    SettingsChange {
        instructions: Some(next),
        ..Default::default()
    }
}

fn agents_file(bench: &Bench) -> PathBuf {
    bench.exec_dir.join("opencode-config/AGENTS.md")
}

fn boots(bench: &Bench) -> usize {
    bench
        .fake
        .entries()
        .iter()
        .filter(|entry| entry["boot"] == true)
        .count()
}

// Смена текста приходит модели сообщением `<system-update>` на следующем шаге: перезапуск не
// нужен, файл меняется целиком и только для владельца.
#[tokio::test]
async fn preset_change_rewrites_the_file_and_keeps_the_server() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut bench = Bench::new(two_turns());
    bench.spec.instructions = instructions(InstructionMode::Clean, "");
    let started = bench.start_ok().await;
    let mut first = bench.input("первый");
    first.settings = Some(instructions_change(preset("Новый текст", 2)));
    assert_eq!(bench.adapter.validate_transmission(&first), Ok(()));
    bench.accepted(&first).await;
    assert_eq!(
        std::fs::read_to_string(agents_file(&bench)).unwrap(),
        "Новый текст"
    );
    let mode = std::fs::metadata(agents_file(&bench)).unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    bench.until_finished(first.command_id).await;
    let mut second = bench.input("второй");
    second.settings = Some(instructions_change(instructions(
        InstructionMode::Clean,
        "",
    )));
    bench.accepted(&second).await;
    assert!(!agents_file(&bench).exists());
    assert_eq!(boots(&bench), 1, "no restart");
    assert_eq!(bench.fake.pids(), vec![started.cli_pid]);
    bench.close(CloseMode::Graceful).await;
}

// Хаб настроек не применил: перед следующим вводом файл возвращается к прежнему тексту.
#[tokio::test]
async fn refused_input_brings_the_previous_instructions_back() {
    let mut script = two_turns();
    let session = session_of(&script);
    script.steps.retain(|step| {
        !step
            .expected_path()
            .is_some_and(|path| path.ends_with("/prompt"))
    });
    script.set_route(
        "POST",
        &format!("/api/session/{session}/prompt"),
        vec![
            Reply {
                status: 400,
                body: Some(json!({"_tag": "InvalidRequestError"})),
                ..Default::default()
            },
            Reply {
                status: 400,
                body: Some(json!({"_tag": "InvalidRequestError"})),
                ..Default::default()
            },
        ],
    );
    let mut bench = Bench::new(script);
    bench.spec.instructions = preset("Было", 1);
    bench.start_ok().await;
    let mut input = bench.input("x");
    input.settings = Some(instructions_change(preset("Стало", 2)));
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Rejected(reason) if reason == "InvalidRequestError"
    ));
    assert_eq!(
        std::fs::read_to_string(agents_file(&bench)).unwrap(),
        "Стало"
    );
    let next = bench.input("y");
    assert!(matches!(
        bench.transmit(&next).await,
        TransmitOutcome::Rejected(_)
    ));
    assert_eq!(
        std::fs::read_to_string(agents_file(&bench)).unwrap(),
        "Было"
    );
    bench.close(CloseMode::Graceful).await;
}

// «Как у владельца» и остальные режимы различаются окружением запуска: только такая смена
// перезапускает сервер, а сессия та же.
#[tokio::test]
async fn switch_from_owner_restarts_the_server_with_the_same_session() {
    let (script, session) = resumable(two_turns());
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(session.clone());
    bench.spec.instructions = instructions(InstructionMode::Owner, "");
    let started = bench.start_ok().await;
    assert_eq!(bench.env("OPENCODE_CONFIG_DIR"), None);
    let mut input = bench.input("x");
    input.settings = Some(instructions_change(preset("Текст", 1)));
    let outcome = bench.transmit(&input).await;
    assert!(
        !matches!(outcome, TransmitOutcome::Undetermined),
        "{outcome:?}"
    );
    assert_eq!(boots(&bench), 2);
    let pids = bench.fake.pids();
    assert_eq!(pids.len(), 1, "{pids:?}");
    assert_ne!(pids[0], started.cli_pid);
    let boot = bench
        .fake
        .entries()
        .into_iter()
        .rfind(|entry| entry["boot"] == true)
        .unwrap();
    assert_eq!(
        boot["env"]["OPENCODE_CONFIG_DIR"],
        bench.exec_dir.join("opencode-config").to_str().unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(agents_file(&bench)).unwrap(),
        "Текст"
    );
    let event = bench.event().await;
    assert!(
        matches!(event, AdapterEvent::CliRestarted { cli_pid, .. } if cli_pid == pids[0]),
        "{event:?}"
    );
    let creates = bench
        .fake
        .requests()
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request) == "/api/session")
        .count();
    assert_eq!(creates, 0, "the session survives the restart");
    bench.close(CloseMode::Graceful).await;
}

// Каталог не готов: работающий сервер не тронут, ввод отклонён.
#[tokio::test]
async fn restart_that_cannot_prepare_leaves_the_server_running() {
    let mut bench = Bench::new(ready());
    bench.spec.instructions = instructions(InstructionMode::Owner, "");
    let started = bench.start_ok().await;
    std::fs::write(bench.exec_dir.join("opencode-config"), "не каталог").unwrap();
    let mut input = bench.input("x");
    input.settings = Some(instructions_change(preset("Текст", 1)));
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Rejected(reason) if reason == "instructions_change_failed"
    ));
    assert_eq!(bench.fake.pids(), vec![started.cli_pid]);
    bench.close(CloseMode::Graceful).await;
}

fn resumable(mut script: Script) -> (Script, String) {
    let session = session_of(&script);
    script.set_route(
        "GET",
        &format!("/api/session/{session}"),
        vec![Reply {
            body: Some(json!({"data": {"id": session}})),
            ..Default::default()
        }],
    );
    script.set_route(
        "PATCH",
        &format!("/api/session/{session}"),
        vec![reply_204()],
    );
    script.set_route(
        "POST",
        &format!("/api/session/{session}/model"),
        vec![reply_204()],
    );
    (script, session)
}

// Новый запуск упал: возвращается прежняя конфигурация, ввод отклонён, сессия живёт.
#[tokio::test]
async fn failed_restart_respawns_the_previous_server_and_rejects_the_input() {
    let (script, session) = resumable(ready());
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(session);
    bench.spec.instructions = instructions(InstructionMode::Owner, "");
    let started = bench.start_ok().await;
    let flag = bench.fake.dir.path().join("fail-next");
    let wrapper = std::fs::read_to_string(&bench.fake.exe).unwrap();
    std::fs::write(
        &bench.fake.exe,
        wrapper.replacen(
            "exec ",
            &format!(
                "if [ -f '{0}' ]; then rm '{0}'; exit 3; fi\nexec ",
                flag.display()
            ),
            1,
        ),
    )
    .unwrap();
    std::fs::write(&flag, "").unwrap();
    let mut input = bench.input("x");
    input.settings = Some(instructions_change(preset("Текст", 1)));
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Rejected(reason) if reason == "instructions_change_failed"
    ));
    let pids = bench.fake.pids();
    assert_eq!(pids.len(), 1, "{pids:?}");
    assert_ne!(pids[0], started.cli_pid);
    assert!(!agents_file(&bench).exists(), "previous configuration");
    loop {
        if let AdapterEvent::CliRestarted { cli_pid, .. } = bench.event().await {
            assert_eq!(cli_pid, pids[0]);
            break;
        }
    }
    bench.close(CloseMode::Graceful).await;
}

#[test]
fn preset_text_stays_out_of_debug_output() {
    let change = instructions_change(preset("тайный текст", 1));
    let input = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: String::new(),
        files: Vec::new(),
        settings: Some(change.clone()),
    };
    for shown in [format!("{change:?}"), format!("{input:?}")] {
        assert!(!shown.contains("тайный"), "{shown}");
    }
}

/// Правила мод в сессии: точное содержимое проверяется без запуска сервера,
/// применение — одним запуском.
fn expected_session_rules() -> Vec<(&'static str, Value)> {
    vec![
        ("owner", Value::Null),
        (
            "read_only",
            json!([
                {"action": "*", "resource": "*", "effect": "deny"},
                {"action": "read", "resource": "*", "effect": "allow"},
                {"action": "glob", "resource": "*", "effect": "allow"},
                {"action": "grep", "resource": "*", "effect": "allow"},
                {"action": "question", "resource": "*", "effect": "allow"},
                {"action": "subagent", "resource": "*", "effect": "allow"},
                {"action": "todowrite", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_limits", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_presets_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_sessions_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_inspect", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_subscribe", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_unsubscribe", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_wait", "resource": "*", "effect": "allow"},
                {"action": "canterlot_alarm_set", "resource": "*", "effect": "allow"},
                {"action": "canterlot_alarm_cancel", "resource": "*", "effect": "allow"},
                {"action": "canterlot_alarm_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_route_preview", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_add", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_update", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_archive", "resource": "*", "effect": "allow"},
                {"action": "canterlot_release_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_release_get", "resource": "*", "effect": "allow"},
                {"action": "canterlot_release_readiness", "resource": "*", "effect": "allow"},
                {"action": "canterlot_history_search", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_search", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_get", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_write", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_update", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_delete", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_routing_policy", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_spawn_whitelist", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_settings", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_opencode_catalog", "resource": "*", "effect": "allow"},
                {"action": "canterlot_settings_propose_opencode", "resource": "*", "effect": "allow"},
                {"action": "canterlot_runners_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_machine_diagnostics", "resource": "*", "effect": "allow"},
                {"action": "canterlot_machine_config_preflight", "resource": "*", "effect": "allow"},
            ]),
        ),
        (
            "ask",
            json!([
                {"action": "*", "resource": "*", "effect": "ask"},
                {"action": "question", "resource": "*", "effect": "allow"},
                {"action": "todowrite", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_limits", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_presets_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_sessions_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_inspect", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_subscribe", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_unsubscribe", "resource": "*", "effect": "allow"},
                {"action": "canterlot_session_wait", "resource": "*", "effect": "allow"},
                {"action": "canterlot_alarm_set", "resource": "*", "effect": "allow"},
                {"action": "canterlot_alarm_cancel", "resource": "*", "effect": "allow"},
                {"action": "canterlot_alarm_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_route_preview", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_add", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_update", "resource": "*", "effect": "allow"},
                {"action": "canterlot_plan_archive", "resource": "*", "effect": "allow"},
                {"action": "canterlot_release_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_release_get", "resource": "*", "effect": "allow"},
                {"action": "canterlot_release_readiness", "resource": "*", "effect": "allow"},
                {"action": "canterlot_history_search", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_search", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_get", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_write", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_update", "resource": "*", "effect": "allow"},
                {"action": "canterlot_memory_delete", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_routing_policy", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_spawn_whitelist", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_settings", "resource": "*", "effect": "allow"},
                {"action": "canterlot_canterlot_opencode_catalog", "resource": "*", "effect": "allow"},
                {"action": "canterlot_settings_propose_opencode", "resource": "*", "effect": "allow"},
                {"action": "canterlot_runners_list", "resource": "*", "effect": "allow"},
                {"action": "canterlot_machine_diagnostics", "resource": "*", "effect": "allow"},
                {"action": "canterlot_machine_config_preflight", "resource": "*", "effect": "allow"},
            ]),
        ),
    ]
}

#[test]
fn permission_modes_shape_the_session_rules() {
    for (mode, rules) in expected_session_rules() {
        // Создание сессии кладёт ruleset(): у владельца ключа нет вовсе.
        assert_eq!(
            PermissionMode::parse(mode)
                .unwrap()
                .ruleset()
                .unwrap_or(Value::Null),
            rules,
            "{mode}"
        );
    }
    // В OpenCode действует последнее совпавшее правило.
    for (mode, default, read_like) in [("ask", "ask", "allow"), ("read_only", "deny", "allow")] {
        let rules = PermissionMode::parse(mode)
            .unwrap()
            .session_rules()
            .as_array()
            .unwrap()
            .clone();
        let effect = |tool: &str| {
            rules
                .iter()
                .rev()
                .find(|rule| rule["action"] == tool || rule["action"] == "*")
                .unwrap()["effect"]
                .clone()
        };
        for tool in [
            "canterlot_sessions_list",
            "canterlot_session_inspect",
            "canterlot_session_subscribe",
            "canterlot_session_unsubscribe",
            "canterlot_session_wait",
            "canterlot_plan_list",
            "canterlot_plan_add",
            "canterlot_plan_update",
            "canterlot_plan_archive",
            "canterlot_release_list",
            "canterlot_release_get",
            "canterlot_release_readiness",
            "canterlot_history_search",
            "canterlot_machine_diagnostics",
            "canterlot_machine_config_preflight",
        ] {
            assert_eq!(effect(tool), read_like, "{mode} {tool}");
        }
        for tool in [
            "canterlot_session_send",
            "canterlot_session_spawn",
            "canterlot_session_accept",
            "canterlot_session_interrupt",
            "canterlot_session_stop",
            "canterlot_spawn_cancel",
            "canterlot_plan_adopt",
            "canterlot_release_create",
            "canterlot_release_update",
            "canterlot_release_stage",
            "canterlot_release_evidence",
        ] {
            assert_eq!(effect(tool), default, "{mode} {tool}");
        }
    }
}

#[tokio::test]
async fn session_create_carries_the_mode_rules() {
    let mut bench = Bench::new(session_only());
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let requests = bench.fake.requests();
    let create = find(&requests, "POST", "/api/session").unwrap();
    let rules = expected_session_rules()
        .into_iter()
        .find(|(mode, _)| *mode == "ask")
        .unwrap()
        .1;
    assert_eq!(create["body"]["permissions"], rules);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn unknown_mode_stops_before_the_cli_starts() {
    let mut bench = Bench::new(session_only());
    bench.spec.permission_mode = "yolo".into();
    assert_eq!(bench.fail_reason().await, "unknown_permission_mode");
    assert!(bench.fake.requests().is_empty());
}

#[tokio::test]
async fn database_of_the_owner_is_refused() {
    let home = std::env::var("HOME").unwrap();
    let root = format!("{home}/.local/share/opencode/canterlot-never-created");
    let mut bench = Bench::with_config(session_only(), |cfg| {
        cfg.data_root = Some(root.clone().into());
    });
    assert_eq!(bench.fail_reason().await, "data_root_refused");
    assert!(bench.fake.requests().is_empty());
    assert!(!std::path::Path::new(&root).exists());
}

#[tokio::test]
async fn old_cli_is_incompatible() {
    let mut script = session_only();
    script.version = "opencode v2.1.3".into();
    let mut bench = Bench::new(script);
    assert_eq!(bench.fail_reason().await, "cli_too_old");
}

#[tokio::test]
async fn missing_cli_is_named() {
    let mut bench = Bench::with_config(session_only(), |cfg| {
        cfg.executable = "/nonexistent/opencode".into();
    });
    assert_eq!(bench.fail_reason().await, "cli_not_found");
}

#[tokio::test]
async fn non_loopback_ready_line_is_refused() {
    for line in [
        r#"{"url":"http://10.0.0.1:4096"}"#,
        r#"{"url":"https://127.0.0.1:4096"}"#,
        r#"{"url":"http://evil.example:4096"}"#,
        r#"{"url":"http://user:pw@127.0.0.1:4096"}"#,
    ] {
        let mut script = session_only();
        script.ready.line = Some(line.into());
        let mut bench = Bench::new(script);
        assert_eq!(bench.fail_reason().await, "server_not_loopback", "{line}");
        bench.fake.wait_gone().await;
    }
}

#[tokio::test]
async fn garbled_ready_line_fails_the_start() {
    let mut script = session_only();
    script.ready.line = Some("Update available".into());
    let mut bench = Bench::new(script);
    assert_eq!(bench.fail_reason().await, "server_not_ready");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn silent_server_hits_the_ready_deadline() {
    let mut script = session_only();
    script.ready.silent = true;
    let mut bench = Bench::new(script);
    bench.adapter.set_ready_wait(Duration::from_millis(300));
    assert_eq!(bench.fail_reason().await, "server_not_ready");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn server_dying_before_the_ready_line_fails_the_start() {
    let mut script = session_only();
    script.ready.exit = Some(7);
    let mut bench = Bench::new(script);
    assert_eq!(bench.fail_reason().await, "server_not_ready");
}

// Строка готовности старого процесса: порт уже никто не слушает.
#[tokio::test]
async fn stale_ready_line_fails_to_connect() {
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = unused.local_addr().unwrap().port();
    drop(unused);
    let mut script = session_only();
    script.ready.line = Some(format!(r#"{{"url":"http://127.0.0.1:{port}"}}"#));
    let mut bench = Bench::new(script);
    assert_eq!(bench.fail_reason().await, "server_unreachable");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn other_server_on_the_port_is_refused_by_pid() {
    let mut script = session_only();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.1.4", "pid": 1})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    assert_eq!(bench.fail_reason().await, "server_identity_mismatch");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn version_of_the_api_must_match_the_cli() {
    let mut script = session_only();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.1.9", "pid": "$PID"})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    assert_eq!(bench.fail_reason().await, "server_identity_mismatch");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn untested_version_runs_with_diagnostics() {
    let mut script = session_only();
    script.version = "opencode v2.2.0".into();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.2.0", "pid": "$PID"})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/openapi.json",
        vec![Reply {
            body: Some(json!({"openapi": "changed"})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let mut kinds = Vec::new();
    for _ in 0..2 {
        match bench.event().await {
            AdapterEvent::Diagnostic { kind, required, .. } => {
                assert!(!required);
                kinds.push(kind);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(kinds, ["untested_cli_version", "openapi_changed"]);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn failed_mcp_is_a_diagnostic_not_a_failed_start() {
    let script = Script::from_capture("start_stream", None).with_canterlot_mcp("failed");
    let mut script = script;
    script.steps.truncate(
        script
            .steps
            .iter()
            .position(|step| step.expected_path().is_some())
            .unwrap()
            + 1,
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    match bench.event().await {
        AdapterEvent::Diagnostic { kind, required, .. } => {
            assert_eq!(kind, "mcp_unavailable");
            assert!(!required);
        }
        other => panic!("{other:?}"),
    }
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn pending_mcp_past_the_deadline_is_a_diagnostic() {
    let mut bench = Bench::new({
        let mut script = session_only();
        let pending = script.route("GET", "/api/mcp").unwrap().replies[0].clone();
        script.set_route("GET", "/api/mcp", vec![pending]);
        script
    });
    bench.adapter.set_warmup_wait(Duration::from_millis(300));
    bench.adapter.set_mcp_wait(Duration::from_millis(300));
    bench.start_ok().await;
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Diagnostic {
            kind: "mcp_unavailable",
            required: false,
            ..
        }
    ));
    bench.close(CloseMode::Graceful).await;
}

/// Делегированная сессия с заданным ответом `/api/mcp` и коротким сроком ожидания списка.
/// Срок готовности остаётся обычным: он же срок опроса агентов, и 300 мс под нагрузкой
/// гейта роняли старт причиной, которую тест не проверяет.
fn isolated(replies: Vec<Reply>) -> Bench {
    let mut script = session_only();
    script.set_route("GET", "/api/mcp", replies);
    let mut bench = Bench::new(script);
    bench.spec.isolate_mcp = true;
    // Срок лишь доказывает, что список не собрался: доказательство не придёт никогда.
    bench.adapter.set_mcp_wait(Duration::from_millis(200));
    bench
}

fn mcp_reply(body: Value) -> Reply {
    Reply {
        body: Some(body),
        ..Reply::default()
    }
}

fn mcp_rows(event: &AdapterEvent) -> Vec<(String, String)> {
    match event {
        AdapterEvent::McpServers { servers } => servers
            .iter()
            .map(|server| (server.name.clone(), server.status.clone()))
            .collect(),
        other => panic!("MCP snapshot expected: {other:?}"),
    }
}

#[tokio::test]
async fn startup_mcp_snapshot_reaches_the_adapter() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    assert_eq!(
        mcp_rows(&bench.raw_event().await),
        [("canterlot".to_owned(), "connected".to_owned())]
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn mcp_status_change_replaces_the_snapshot_without_error_text() {
    let mut bench = Bench::new(session_only());
    let marker = bench.exec_dir.join("mcp-refresh");
    let location = bench.spec.workdir.to_string_lossy().into_owned();
    let mut script = session_only();
    let pending = script.route("GET", "/api/mcp").unwrap().replies[0].clone();
    let connected = mcp_reply(json!({"data": [
        {"name": "canterlot", "status": {"status": "connected"}},
    ]}));
    let changed = mcp_reply(json!({"data": [
        {"name": "canterlot", "status": {"status": "connected"}},
        {"name": "context7", "status": {"status": "failed", "error": "/srv/private/secret"}},
    ]}));
    script.set_route(
        "GET",
        "/api/mcp",
        vec![pending, connected, changed.clone(), changed],
    );
    script.steps.push(Step::WaitFile {
        path: marker.clone(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "mcp.status.changed",
            "location": {"directory": location},
            "data": {"server": "context7"},
        })],
    });
    bench.fake.rewrite(script);

    bench.start_ok().await;
    assert_eq!(
        mcp_rows(&bench.raw_event().await),
        [("canterlot".to_owned(), "connected".to_owned())]
    );

    std::fs::write(&marker, b"go").unwrap();
    let rows = mcp_rows(&bench.raw_event().await);
    assert_eq!(
        rows,
        [
            ("canterlot".to_owned(), "connected".to_owned()),
            ("context7".to_owned(), "failed".to_owned()),
        ]
    );
    assert!(!format!("{rows:?}").contains("secret"));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn process_exit_clears_the_mcp_snapshot_before_the_exit_event() {
    let mut bench = Bench::new(session_only());
    let marker = bench.exec_dir.join("mcp-exit");
    let mut script = session_only();
    script.steps.push(Step::WaitFile {
        path: marker.clone(),
    });
    script.steps.push(Step::Die {
        code: 7,
        kill: false,
    });
    bench.fake.rewrite(script);

    bench.start_ok().await;
    assert!(!mcp_rows(&bench.raw_event().await).is_empty());
    std::fs::write(&marker, b"go").unwrap();

    assert!(mcp_rows(&bench.raw_event().await).is_empty());
    assert!(matches!(
        bench.raw_event().await,
        AdapterEvent::ProcessExited { code: Some(7), .. }
    ));
}

#[tokio::test]
async fn isolated_snapshot_hides_disabled_foreign_rows() {
    let mut bench = delegated(
        vec![mcp_reply(json!({"data": [
            {"name": "canterlot", "status": {"status": "connected"}},
            {"name": "context7", "status": {"status": "disabled"}},
            {"name": "nanokvm", "status": {"status": "disabled"}},
        ]}))],
        true,
    );
    bench.start_ok().await;
    assert_eq!(
        mcp_rows(&bench.raw_event().await),
        [("canterlot".to_owned(), "connected".to_owned())]
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn restart_replaces_the_mcp_snapshot_with_the_new_process() {
    let (script, session) = resumable(two_turns());
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(session);
    bench.spec.instructions = instructions(InstructionMode::Owner, "");
    bench.start_ok().await;
    assert!(!mcp_rows(&bench.raw_event().await).is_empty());

    let mut input = bench.input("x");
    input.settings = Some(instructions_change(preset("Текст", 1)));
    assert!(!matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));

    // Старый снимок не должен остаться текущим: сначала пустой, затем снимок нового процесса.
    let mut cleared = false;
    loop {
        match bench.raw_event().await {
            AdapterEvent::McpServers { servers } if servers.is_empty() => cleared = true,
            AdapterEvent::McpServers { .. } => {
                assert!(cleared, "the old snapshot was not cleared first");
                break;
            }
            _ => {}
        }
    }
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn unproven_server_list_fails_with_a_timeout_reason() {
    let refused = Reply {
        status: 500,
        body: Some(json!({"_tag": "Failure"})),
        ..Reply::default()
    };
    for (name, reply) in [
        ("the list is refused", refused),
        ("unknown shape", mcp_reply(json!({"servers": []}))),
        (
            "data is no list",
            mcp_reply(json!({"data": {"canterlot": {}}})),
        ),
        ("the list stays empty", mcp_reply(json!({"data": []}))),
    ] {
        let mut bench = isolated(vec![reply]);
        assert_eq!(bench.fail_reason().await, "mcp_not_ready", "{name}");
    }
}

#[tokio::test]
async fn isolated_start_refuses_a_foreign_server() {
    let mut bench = isolated(vec![mcp_reply(json!({"data": [
        {"name": "canterlot", "status": {"status": "connected"}},
        {"name": "nanokvm", "status": {"status": "pending"}},
    ]}))]);
    assert_eq!(bench.fail_reason().await, "mcp_isolation_failed");
}

/// Пустой список держится несколько опросов, а потом приходит настоящий: медленное
/// доказательство — не нарушение изоляции. Сроку опроса агентов оставлен запас:
/// ужатый до сотен миллисекунд, он ронял бы здоровый старт под нагрузкой.
#[tokio::test]
async fn slow_proof_of_the_mcp_server_list_is_not_an_isolation_failure() {
    let mut script = session_only();
    // Пять опросов по 100 мс: доказательство приходит после пустых ответов.
    let mut replies = vec![mcp_reply(json!({"data": []})); 5];
    replies.push(mcp_reply(json!({"data": [
        {"name": "canterlot", "status": {"status": "connected"}},
    ]})));
    script.set_route("GET", "/api/mcp", replies);
    let mut bench = Bench::new(script);
    bench.spec.isolate_mcp = true;
    bench.adapter.set_warmup_wait(Duration::from_secs(5));
    bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
}

/// Чужой сервер отклоняется на первом же ответе, без ожидания длинного срока.
#[tokio::test]
async fn foreign_server_is_refused_without_waiting_for_the_deadline() {
    let mut bench = isolated(vec![mcp_reply(json!({"data": [
        {"name": "canterlot", "status": {"status": "pending"}},
        {"name": "nanokvm", "status": {"status": "connected"}},
    ]}))]);
    bench.adapter.set_mcp_wait(Duration::from_secs(90));
    // Длинный срок задан, но чужой сервер должен отказать на первом же ответе.
    let failed = bench.adapter.start(&bench.spec, &bench.group).await;
    assert!(
        matches!(
            failed,
            Err(AdapterError::StartFailed("mcp_isolation_failed"))
        ),
        "{failed:?}"
    );
}

/// Процесс сервера ушёл, пока шло ожидание MCP: связь потеряна, а не timeout изоляции.
#[tokio::test]
async fn server_dying_while_waiting_for_mcp_is_server_unreachable() {
    let mut script = session_only();
    script.set_route(
        "GET",
        "/api/mcp",
        vec![mcp_reply(json!({"data": [
            {"name": "canterlot", "status": {"status": "pending"}},
        ]}))],
    );
    script.steps.push(Step::Stall { ms: 50 });
    script.steps.push(Step::Die {
        code: 7,
        kill: false,
    });
    let mut bench = Bench::new(script);
    bench.spec.isolate_mcp = true;
    bench.adapter.set_warmup_wait(Duration::from_millis(300));
    bench.adapter.set_mcp_wait(Duration::from_secs(5));
    assert_eq!(bench.fail_reason().await, "server_unreachable");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn isolated_start_fails_when_our_mcp_server_reports_failure() {
    let mut bench = isolated(vec![mcp_reply(json!({"data": [
        {"name": "canterlot", "status": {"status": "failed", "error": "spawn failed"}},
    ]}))]);
    assert_eq!(bench.fail_reason().await, "mcp_not_ready");
}

#[tokio::test]
async fn isolated_start_goes_on_when_the_list_proves_there_is_only_canterlot() {
    let mut bench = isolated(vec![mcp_reply(json!({"data": [
        {"name": "canterlot", "status": {"status": "pending"}},
    ]}))]);
    bench.start_ok().await;
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Diagnostic {
            kind: "mcp_unavailable",
            required: false,
            ..
        }
    ));
    bench.close(CloseMode::Graceful).await;
}

const FAKE_KEY: &str = "ctx7-FAKE-not-a-real-key";

/// Делегат с `delegate_mcp_servers = ["context7"]`; `owner_has` кладёт сервер владельцу.
fn delegated(replies: Vec<Reply>, owner_has: bool) -> Bench {
    let bench = isolated(replies);
    let owner = bench.fake.dir.path().join("owner-config");
    std::fs::create_dir_all(&owner).unwrap();
    let mut servers = json!({"nanokvm": {"type": "local", "command": ["/bin/true"]}});
    if owner_has {
        servers["context7"] = json!({"type": "remote", "url": "https://mcp.context7.example/mcp",
            "headers": {"Authorization": format!("Bearer {FAKE_KEY}")}});
    }
    std::fs::write(
        owner.join("opencode.json"),
        json!({"mcp": {"servers": servers}}).to_string(),
    )
    .unwrap();
    Bench {
        adapter: bench
            .adapter
            .with_delegate_mcp_servers(&["context7".to_owned()]),
        ..bench
    }
}

fn delegate_list(names: &[&str]) -> Reply {
    mcp_reply(
        json!({"data": names.iter().map(|name| json!({"name": name, "status": {"status": "connected"}})).collect::<Vec<_>>()}),
    )
}

#[tokio::test]
async fn delegated_start_accepts_the_allowed_server_and_still_refuses_an_extra_one() {
    let mut bench = delegated(vec![delegate_list(&["canterlot", "context7"])], true);
    bench.start_ok().await;
    let copy =
        std::fs::read_to_string(bench.exec_dir.join("opencode-config/opencode.json")).unwrap();
    let copy: Value = serde_json::from_str(&copy).unwrap();
    let kept: Vec<_> = copy["mcp"]["servers"].as_object().unwrap().keys().collect();
    assert_eq!(kept, ["context7"]);
    bench.close(CloseMode::Graceful).await;

    let mut bench = delegated(
        vec![delegate_list(&["canterlot", "context7", "nanokvm"])],
        true,
    );
    assert_eq!(bench.fail_reason().await, "mcp_isolation_failed");

    // Сервер не попал в копию — значит, он чужой и для проверки.
    let mut bench = delegated(vec![delegate_list(&["canterlot", "context7"])], false);
    assert_eq!(bench.fail_reason().await, "mcp_isolation_failed");
}

#[tokio::test]
async fn delegated_start_skips_a_missing_allowed_server_with_one_named_diagnostic() {
    let mut bench = delegated(vec![delegate_list(&["canterlot"])], false);
    bench.start_ok().await;
    let mut events = Vec::new();
    while let Ok(event) =
        tokio::time::timeout(Duration::from_millis(200), bench.adapter.next_event()).await
    {
        events.push(event);
    }
    let missing: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::Diagnostic {
                kind: "delegate_mcp_missing",
                required: false,
                field_names,
                ..
            } => Some(field_names.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(missing, [vec!["context7".to_owned()]], "{events:?}");
    assert!(!format!("{events:?}").contains("nanokvm"));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn owner_session_still_starts_when_the_server_list_is_refused() {
    let mut script = session_only();
    let refused = Reply {
        status: 500,
        body: Some(json!({"_tag": "Failure"})),
        ..Reply::default()
    };
    script.set_route("GET", "/api/mcp", vec![refused]);
    let mut bench = Bench::new(script);
    bench.adapter.set_warmup_wait(Duration::from_millis(300));
    bench.start_ok().await;
    assert!(matches!(
        bench.raw_event().await,
        AdapterEvent::Diagnostic {
            kind: "mcp_unavailable",
            required: false,
            ..
        }
    ));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn agents_are_polled_until_the_location_is_up() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    let polls = bench
        .fake
        .requests()
        .iter()
        .filter(|request| path_of(request) == "/api/agent")
        .count();
    assert!(polls >= 2, "the capture starts with an empty list: {polls}");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn empty_agent_list_past_the_deadline_fails_the_start() {
    let mut script = session_only();
    let empty = script.route("GET", "/api/agent").unwrap().replies[0].clone();
    script.set_route("GET", "/api/agent", vec![empty]);
    let mut bench = Bench::new(script);
    bench.adapter.set_warmup_wait(Duration::from_millis(300));
    assert_eq!(bench.fail_reason().await, "agents_unavailable");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn refused_session_fails_the_start() {
    let mut script = session_only();
    let last = script.steps.len() - 1;
    if let Step::Expect { reply, .. } = &mut script.steps[last] {
        *reply = Reply {
            status: 400,
            body: Some(json!({"_tag": "InvalidRequestError", "message": "секрет"})),
            ..Default::default()
        };
    }
    let mut bench = Bench::new(script);
    assert_eq!(bench.fail_reason().await, "session_create_failed");
    bench.fake.wait_gone().await;
}

fn resume_script(found: bool) -> (Script, String) {
    let id = "ses_11112222333344445555666677778888".to_owned();
    let mut script = ready();
    script.steps.clear();
    let session = if found {
        Reply {
            body: Some(json!({"data": {"id": id, "title": "canterlot"}})),
            ..Default::default()
        }
    } else {
        Reply {
            status: 404,
            body: Some(json!({"_tag": "SessionNotFoundError", "sessionID": id})),
            ..Default::default()
        }
    };
    script.set_route("GET", &format!("/api/session/{id}"), vec![session]);
    for (method, path) in [
        ("PATCH", format!("/api/session/{id}")),
        ("POST", format!("/api/session/{id}/model")),
    ] {
        script.set_route(
            method,
            &path,
            vec![Reply {
                status: 204,
                ..Default::default()
            }],
        );
    }
    (script, id)
}

#[tokio::test]
async fn resume_reapplies_rules_and_model_to_the_same_session() {
    let (script, id) = resume_script(true);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id.clone());
    bench.spec.permission_mode = "read_only".into();
    let started = bench.start_ok().await;
    assert_eq!(started.native_conversation_id, id);
    let requests = bench.fake.requests();
    assert!(find(&requests, "POST", "/api/session").is_none());
    let patch = find(&requests, "PATCH", &id).unwrap();
    assert_eq!(patch["body"]["permissions"][0]["effect"], "deny");
    let model = find(&requests, "POST", "/model").unwrap();
    assert_eq!(
        model["body"]["model"],
        json!({"id": "fake-1", "providerID": "fake", "variant": "high"})
    );
    bench.close(CloseMode::Graceful).await;
}

// Правила прошлого режима лежат в базе: `owner` без явной очистки унаследовал бы их.
#[tokio::test]
async fn resume_in_owner_mode_clears_the_rules_of_the_session() {
    let (script, id) = resume_script(true);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id.clone());
    bench.spec.permission_mode = "owner".into();
    bench.start_ok().await;
    let requests = bench.fake.requests();
    let patch = find(&requests, "PATCH", &id).expect("rules");
    assert_eq!(patch["body"], json!({"permissions": []}));
    bench.close(CloseMode::Graceful).await;
}

// Потомок копирует правила один раз, при создании, а субагент продолжает его по `sessionID`:
// без этого запрос после возобновления обошёл бы `read_only` по старым правилам потомка.
#[tokio::test]
async fn resume_reapplies_rules_to_old_children() {
    let (mut script, id) = resume_script(true);
    script.set_route(
        "GET",
        "/api/session",
        vec![Reply {
            body: Some(json!({"data": [{"id": "ses_child"}, {"id": "ses_gone"}]})),
            ..Default::default()
        }],
    );
    script.set_route("PATCH", "/api/session/ses_child", vec![reply_204()]);
    script.set_route(
        "PATCH",
        "/api/session/ses_gone",
        vec![Reply {
            status: 404,
            body: Some(json!({"_tag": "SessionNotFoundError"})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id);
    bench.spec.permission_mode = "read_only".into();
    bench.start_ok().await;
    let requests = bench.fake.requests();
    let patch = find(&requests, "PATCH", "ses_child").expect("rules of the child");
    assert_eq!(patch["body"]["permissions"][0]["effect"], "deny");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn resume_fails_when_a_child_keeps_its_old_rules() {
    let (mut script, id) = resume_script(true);
    script.set_route(
        "GET",
        "/api/session",
        vec![Reply {
            body: Some(json!({"data": [{"id": "ses_child"}]})),
            ..Default::default()
        }],
    );
    script.set_route(
        "PATCH",
        "/api/session/ses_child",
        vec![Reply {
            status: 500,
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id);
    assert_eq!(bench.fail_reason().await, "resume_failed");
    bench.fake.wait_gone().await;
}

// У корневой сессии могут быть сотни потомков, а старый продолжается и с дальней страницы.
#[tokio::test]
async fn children_are_read_past_the_first_page() {
    let (mut script, id) = resume_script(true);
    let first: Vec<Value> = (0..100)
        .map(|n| json!({"id": format!("ses_{n}")}))
        .collect();
    script.set_route(
        "GET",
        "/api/session",
        vec![
            Reply {
                body: Some(json!({"data": first, "cursor": {"next": "page2"}})),
                ..Default::default()
            },
            Reply {
                body: Some(json!({"data": [{"id": "ses_far"}], "cursor": {"next": "page3"}})),
                ..Default::default()
            },
        ],
    );
    script.set_route("PATCH", "/api/session/ses_far", vec![reply_204()]);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id);
    bench.start_ok().await;
    let requests = bench.fake.requests();
    let queries: Vec<&str> = requests
        .iter()
        .filter(|request| request["method"] == "GET" && path_of(request) == "/api/session")
        .map(|request| request["query"].as_str().unwrap())
        .collect();
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert_eq!(queries[1], "limit=100&cursor=page2");
    assert!(find(&requests, "PATCH", "ses_far").is_some());
    bench.close(CloseMode::Graceful).await;
}

// Возобновление с сотней потомков укладывается в срок старта: чтение проекций
// идёт не по одному запросу, а пачками.
#[tokio::test]
async fn many_children_are_reconciled_within_the_start_wait() {
    let (mut script, id) = resume_script(true);
    let page = |from: usize, to: usize, cursor: Option<&str>| {
        let mut data: Vec<Value> = (from..to)
            .map(|n| json!({"id": format!("ses_{n}")}))
            .collect();
        if cursor.is_none() {
            data.push(json!({"id": "ses_far"}));
        }
        let mut body = json!({"data": data});
        if let Some(next) = cursor {
            body["cursor"] = json!({"next": next});
        }
        Reply {
            body: Some(body),
            ..Default::default()
        }
    };
    script.set_route(
        "GET",
        "/api/session",
        vec![page(0, 100, Some("page2")), page(100, 149, None)],
    );
    script.set_route("PATCH", "/api/session/ses_far", vec![reply_204()]);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id);
    bench.start_ok().await;
    let requests = bench.fake.requests();
    let queries: Vec<&str> = requests
        .iter()
        .filter(|request| request["method"] == "GET" && path_of(request) == "/api/session")
        .map(|request| request["query"].as_str().unwrap())
        .collect();
    assert_eq!(
        queries,
        [
            "parentID=ses_11112222333344445555666677778888&limit=100",
            "limit=100&cursor=page2",
        ],
        "{queries:?}"
    );
    let patches = requests
        .iter()
        .filter(|request| {
            request["method"] == "PATCH" && path_of(request).starts_with("/api/session/ses_")
        })
        .count();
    // Правила получают и сама сессия, и каждые из 150 потомков.
    assert_eq!(patches, 151, "every session gets the rules");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn resume_of_a_lost_session_fails_the_start() {
    let (script, id) = resume_script(false);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id);
    assert_eq!(bench.fail_reason().await, "resume_failed");
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn graceful_close_uses_the_stdin_lease() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    assert!(!bench.fake.pids().is_empty());
    let started = std::time::Instant::now();
    bench.close(CloseMode::Graceful).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn graceful_close_escalates_to_term_then_kill() {
    let mut script = session_only();
    script.ignore_eof = true;
    let mut bench = Bench::new(script);
    bench.adapter.set_stop_grace(Duration::from_millis(100));
    bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;

    let mut script = session_only();
    script.ignore_eof = true;
    script.ignore_term = true;
    let mut bench = Bench::new(script);
    bench.adapter.set_stop_grace(Duration::from_millis(100));
    bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn force_close_kills_at_once() {
    let mut script = session_only();
    script.ignore_eof = true;
    script.ignore_term = true;
    let mut bench = Bench::new(script);
    bench.adapter.set_stop_grace(Duration::from_secs(30));
    bench.start_ok().await;
    let started = std::time::Instant::now();
    bench.close(CloseMode::Force).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn dropped_adapter_leaves_no_server_behind() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    let Bench { fake, adapter, .. } = bench;
    drop(adapter);
    fake.wait_gone().await;
}

#[tokio::test]
async fn cancelled_start_leaves_no_server_behind() {
    let mut script = session_only();
    script.set_route(
        "GET",
        "/api/mcp",
        vec![Reply {
            stall_ms: 30_000,
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    let cut = tokio::time::timeout(
        Duration::from_millis(300),
        bench.adapter.start(&bench.spec, &bench.group),
    )
    .await;
    assert!(cut.is_err());
    let Bench { fake, adapter, .. } = bench;
    drop(adapter);
    fake.wait_gone().await;
}

#[tokio::test]
async fn server_exit_reaches_the_supervisor() {
    // Сервер умирает, когда тест его отпустит после старта: секундная пауза двойника под
    // нагрузкой кончалась посреди старта, и тот падал с agents_unavailable.
    let gate = tempfile::tempdir().unwrap();
    let release = gate.path().join("die");
    let mut script = session_only();
    script.steps.push(Step::WaitFile {
        path: release.clone(),
    });
    script.steps.push(Step::Die {
        code: 9,
        kill: false,
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    std::fs::write(&release, []).unwrap();
    loop {
        match bench.event().await {
            AdapterEvent::ProcessExited { code, signal } => {
                assert_eq!((code, signal), (Some(9), None));
                break;
            }
            AdapterEvent::Diagnostic { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn second_start_is_refused() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    assert!(matches!(
        bench.start().await,
        Err(AdapterError::AlreadyStarted)
    ));
    bench.close(CloseMode::Graceful).await;
}

#[test]
fn registry_builds_the_adapter_from_context_with_supervisor_paths() {
    use canterlot_worker::adapter::{AdapterContext, registry_with};
    let context = AdapterContext {
        transmit_deadline: Duration::from_secs(1),
        ready_deadline: Duration::from_secs(1),
        exec_dir: PathBuf::from("/tmp/x"),
        claude_code: None,
        codex: None,
        opencode: Some(OpenCodeConfig::default()),
        pi: None,
        delegate_mcp_servers: Vec::new(),
    };
    let adapter = registry_with("opencode", &context).unwrap();
    assert!(adapter.capabilities().interrupt_keeps_process);
}

#[tokio::test]
async fn first_turn_runs_from_prompt_to_run_finished() {
    let mut bench = Bench::new(ready());
    let started = bench.start_ok().await;
    let input = bench.input("say hello");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(text_of(&events, "Reasoning"), ["think more"]);
    assert_eq!(text_of(&events, "Text"), ["Hello world"]);
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));
    let AdapterEvent::RunFinished {
        usage,
        context_tokens,
        context_window_tokens,
        ..
    } = events.last().unwrap()
    else {
        unreachable!();
    };
    assert_eq!(usage[0].input_tokens, 70);
    assert_eq!(usage[0].output_tokens, 20);
    assert_eq!(*context_tokens, 100);
    assert_eq!(*context_window_tokens, 200_000);
    let requests = bench.fake.requests();
    let prompt = find(&requests, "POST", "/prompt").unwrap();
    assert_eq!(
        path_of(prompt),
        format!("/api/session/{}/prompt", started.native_conversation_id)
    );
    assert_eq!(
        prompt["body"],
        json!({
            "id": format!("msg_{}", input.command_id.simple()),
            "text": "say hello",
            "delivery": "queue",
            "metadata": {"canterlot_command": input.command_id.to_string()},
        })
    );
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;
}

// Исходы ввода на общем стенде: приёмы, отказы и неопределённые доставки идут
// подряд, утверждения видят срез журнала своего случая.
#[tokio::test]
async fn prompt_outcomes_on_a_shared_bench() {
    let refused = |status: u16, tag: &str| {
        Some(Reply {
            status,
            body: Some(json!({"_tag": tag, "message": "текст для модели"})),
            ..Default::default()
        })
    };
    let foreign = || {
        Some(Reply {
            body: Some(json!({"data": {"id": "msg_someone_else"}})),
            ..Default::default()
        })
    };
    let failed = || {
        Some(Reply {
            status: 500,
            body: Some(json!({"_tag": "UnknownError"})),
            ..Default::default()
        })
    };
    let mut bench = bench_with_turns(vec![
        (None, TurnEnd::Succeeded), // первый ход доходит до конца
        (None, TurnEnd::Succeeded), // второй ход доходит до конца
        (refused(400, "InvalidRequestError"), TurnEnd::Rejected),
        (None, TurnEnd::Succeeded), // сессия usable после 400
        (refused(409, "ConflictError"), TurnEnd::Rejected),
        (None, TurnEnd::Succeeded), // сессия usable после 409
        (refused(404, "SessionNotFoundError"), TurnEnd::Rejected),
        (None, TurnEnd::Succeeded),     // сессия usable после 404
        (failed(), TurnEnd::Rejected),  // 500 оставляет ввод неподтверждённым
        (None, TurnEnd::Succeeded),     // повтор без истории уходит один раз
        (None, TurnEnd::Succeeded),     // вложение путём в тексте
        (foreign(), TurnEnd::Rejected), // чужой id не доказательство
    ]);
    let started = bench.start_ok().await;

    // Два хода в одном процессе, у каждого свой конец.
    let first = bench.input("remember");
    bench.accepted(&first).await;
    let events = bench.until_finished(first.command_id).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AdapterEvent::RunFinished { .. }))
            .count(),
        1
    );
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));
    let second = bench.input("what did I say");
    bench.accepted(&second).await;
    bench.until_finished(second.command_id).await;

    // Отказы называют ошибку, сессия принимает следующий ввод.
    for (status, tag) in [
        (400, "InvalidRequestError"),
        (409, "ConflictError"),
        (404, "SessionNotFoundError"),
    ] {
        let _ = status;
        let input = bench.input("x");
        match bench.transmit(&input).await {
            TransmitOutcome::Rejected(reason) => assert_eq!(reason, tag),
            other => panic!("{other:?}"),
        }
        let next = bench.input("y");
        assert!(!matches!(
            bench.transmit(&next).await,
            TransmitOutcome::Rejected(reason) if reason == "turn_active"
        ));
        bench.until_finished(next.command_id).await;
    }

    // 500 ничего не доказывает, повторной отправки нет: запись не найдена,
    // исполнение освобождается, ввод остаётся неподтверждённым.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    let outcome = bench.transmit(&input).await;
    assert!(matches!(outcome, TransmitOutcome::Undetermined));
    let events = bench.until_finished(input.command_id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::InputAccepted { .. }))
    );
    let requests = bench.since(mark);
    assert_eq!(
        requests
            .iter()
            .filter(|request| path_of(request).ends_with("/prompt"))
            .count(),
        1,
        "no automatic resend"
    );
    let session = &started.native_conversation_id;
    assert!(find(&requests, "GET", &format!("{session}/inbox")).is_some());

    // Повтор без истории уходит один раз.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("say hello");
    input.attempt = 2;
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    assert_eq!(
        bench
            .since(mark)
            .iter()
            .filter(|r| path_of(r).ends_with("/prompt"))
            .count(),
        1
    );

    // Вложение идёт путём в тексте, а не файлом.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("смотри");
    input.files = vec![canterlot_worker::adapter::LocalFile {
        path: "/tmp/отчёт.pdf".into(),
        name: "отчёт.pdf".into(),
        mime: "application/pdf".into(),
        size: 5,
        image: false,
    }];
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let requests = bench.since(mark);
    let body = &find(&requests, "POST", "/prompt").unwrap()["body"];
    assert!(body["text"].as_str().unwrap().contains("/tmp/отчёт.pdf"));
    assert!(body.get("files").is_none());

    // Повтор проверяет историю и не пересылает ввод.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.attempt = 2;
    let session = &started.native_conversation_id;
    let id = format!("msg_{}", input.command_id.simple());
    bench.fake.write_override(
        "GET",
        &format!("/api/session/{session}/message/{id}"),
        &json!({"data": {"id": id, "type": "user"}}),
    );
    match bench.transmit(&input).await {
        TransmitOutcome::Accepted(proof) => assert_eq!(proof.kind, "opencode_history"),
        other => panic!("{other:?}"),
    }
    bench.until_finished(input.command_id).await;
    assert!(find(&bench.since(mark), "POST", "/prompt").is_none());

    // Чужой id в ответе не доказательство. Случай последний: сверка дойдёт своим
    // чередом, а стенд закроется раньше — ждать её нечего.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    assert_eq!(
        bench
            .since(mark)
            .iter()
            .filter(|request| path_of(request).ends_with("/prompt"))
            .count(),
        1
    );
    bench.close(CloseMode::Graceful).await;
}

// Зависший ответ подтверждается поздно: срок стенда короткий, иначе таблица
// висела бы весь срок передачи на каждом случае.
#[tokio::test]
async fn timed_out_prompts_are_proven_late() {
    let stalled = || {
        Some(Reply {
            status: 200,
            body: Some(json!({"data": {"id": "msg_stalled"}})),
            stall_ms: 30_000,
            ..Default::default()
        })
    };
    let mut bench = Bench::with_deadline(
        turns_script(vec![
            // Ответ завис, а ход идёт: конец приходит потоком.
            (stalled(), TurnEnd::Succeeded),
            // Потока нет, доказательство только в проекции.
            (stalled(), TurnEnd::Rejected),
        ]),
        // Ответ завис на 30 с: короткий срок детерминированно даёт Undetermined.
        Duration::from_millis(200),
        |_| {},
    );
    let started = bench.start_ok().await;

    // Доказательство приходит событием потока.
    let input = bench.input("x");
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    let events = bench.until_finished(input.command_id).await;
    let accepted = events
        .iter()
        .filter(|event| {
            matches!(event, AdapterEvent::InputAccepted { command_id } if *command_id == input.command_id)
        })
        .count();
    assert_eq!(accepted, 1, "{events:?}");
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));

    // Потока нет, доказательство только в проекции.
    let input = bench.input("y");
    let session = &started.native_conversation_id;
    let id = format!("msg_{}", input.command_id.simple());
    bench.fake.write_override(
        "GET",
        &format!("/api/session/{session}/inbox"),
        &json!({"data": [{"id": id, "sessionID": session, "type": "user"}]}),
    );
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Undetermined
    ));
    assert!(matches!(
        bench.event().await,
        AdapterEvent::InputAccepted { command_id } if command_id == input.command_id
    ));
    bench.close(CloseMode::Force).await;
}

#[tokio::test]
async fn second_input_during_a_turn_is_rejected_not_steered() {
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .rposition(|step| matches!(step, Step::Emit { .. }))
        .unwrap();
    script.steps.insert(position, Step::Stall { ms: 300 });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let first = bench.input("one");
    bench.accepted(&first).await;
    let second = bench.input("two");
    assert!(matches!(
        bench.transmit(&second).await,
        TransmitOutcome::Rejected(reason) if reason == "turn_active"
    ));
    bench.until_finished(first.command_id).await;
    bench.close(CloseMode::Graceful).await;
}
#[tokio::test]
async fn cyrillic_text_survives_the_stream_and_the_input() {
    let mut script = ready();
    for step in &mut script.steps {
        let Step::Emit { events } = step else {
            continue;
        };
        for event in events {
            if let Some(delta) = event["data"].get_mut("delta")
                && let Some(value) = delta.as_str()
            {
                *delta = value.replace("Hello ", "Привет, ").into();
            }
            if let Some(text) = event["data"].get_mut("text")
                && let Some(value) = text.as_str()
            {
                *text = value.replace("Hello ", "Привет, ").into();
            }
        }
    }
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("Скажи привет");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(text_of(&events, "Text"), ["Привет, world"]);
    let requests = bench.fake.requests();
    assert_eq!(
        find(&requests, "POST", "/prompt").unwrap()["body"]["text"],
        "Скажи привет"
    );
    bench.close(CloseMode::Graceful).await;
}

fn go_profile_binding(bench: &Bench) -> GoProfileBinding {
    let profile = bench.fake.dir.path().join("go-profile");
    std::fs::create_dir(&profile).unwrap();
    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).unwrap();
    let key = profile.join("key-v1");
    std::fs::write(&key, "SYNTHETIC-GO-KEY-417").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o400)).unwrap();
    GoProfileBinding::new(
        profile,
        key,
        1,
        vec![
            "opencode-go/deepseek-v4.1-flash".into(),
            "opencode-go/subq-savant-1.4-free".into(),
        ],
        Vec::new(),
        Vec::new(),
    )
    .unwrap()
    .with_permitted_workdir_root(bench.spec.workdir.clone())
    .unwrap()
}

fn go_session_reply(session: &str, mode: PermissionMode) -> Reply {
    Reply {
        body: Some(json!({"data": {
            "id": session,
            "model": {"id": "deepseek-v4.1-flash", "providerID": "opencode-go", "variant": "default"},
            "permissions": mode.session_rules(),
        }})),
        ..Default::default()
    }
}

fn with_go_session_reply(mut script: Script, mode: PermissionMode) -> Script {
    let session = session_of(&script);
    script.set_route(
        "GET",
        &format!("/api/session/{session}"),
        vec![go_session_reply(&session, mode)],
    );
    script
}

fn use_go_profile(mut bench: Bench, permission_mode: &str) -> Bench {
    bench.spec.model = "opencode-go/deepseek-v4.1-flash".into();
    bench.spec.effort = String::new();
    bench.spec.permission_mode = permission_mode.into();
    let binding = go_profile_binding(&bench);
    bench.adapter = bench.adapter.with_go_profile(binding);
    bench
}

const GO_CHILD_SESSION: &str = "ses_child00000000000000000000000";

fn go_read_only_with_child(child_reply: Reply) -> Bench {
    let capture = two_turns();
    let session = session_of(&capture);
    let mut script = with_go_session_reply(resumable(capture).0, PermissionMode::ReadOnly);
    let created = script
        .steps
        .iter()
        .position(|step| matches!(step, Step::Emit { .. }))
        .expect("captured emit step");
    script.steps.insert(
        created,
        Step::Emit {
            events: vec![json!({"type": "session.created",
                "data": {"sessionID": GO_CHILD_SESSION, "parentID": session}})],
        },
    );
    script.set_route(
        "PATCH",
        &format!("/api/session/{GO_CHILD_SESSION}"),
        vec![child_reply],
    );
    use_go_profile(Bench::new(script), "read_only")
}

fn go_registry_model_script(mode: PermissionMode) -> Script {
    let mut script = with_go_session_reply(resumable(ready()).0, mode);
    script.set_route(
        "GET",
        "/api/model",
        vec![Reply {
            body: Some(json!({"data": [{
                "id": "deepseek-v4.1-flash",
                "modelID": "deepseek-v4.1-flash",
                "providerID": "opencode-go",
                "name": "DeepSeek V4.1 Flash",
                "variants": [],
                "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
                "limit": {"context": 200000, "output": 8192}
            }]})),
            ..Default::default()
        }],
    );
    script
}

fn write_registry_fake_wrapper(
    bench: &Bench,
    profile_root: &std::path::Path,
    survive_second_serve: bool,
) {
    let fake = env!("CARGO_BIN_EXE_fake-opencode");
    let script = bench.fake.dir.path().join("script.json");
    let counter = bench.fake.dir.path().join("served-once");
    let database = DataLayout::for_profile(profile_root.to_path_buf())
        .data_home()
        .join("opencode")
        .join("opencode.db");
    let database_dir = database.parent().expect("database parent");
    let second = if survive_second_serve {
        "  exec sleep 60\n".to_owned()
    } else {
        format!("  exec '{fake}' --script '{}' \"$@\"\n", script.display())
    };
    let body = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exec '{fake}' --script '{}' \"$@\"; fi\nif [ \"$1\" = \"serve\" ]; then\n  if [ ! -e '{}' ]; then\n    : > '{}'\n    mkdir -p '{}'\n    chmod 700 '{}'\n    : > '{}'\n    chmod 600 '{}'\n    exec '{fake}' --script '{}' \"$@\"\n  fi\n{second}fi\nexit 2\n",
        script.display(),
        counter.display(),
        counter.display(),
        database_dir.display(),
        database_dir.display(),
        database.display(),
        database.display(),
        script.display(),
    );
    std::fs::write(&bench.fake.exe, body).expect("write registry fake wrapper");
    std::fs::set_permissions(&bench.fake.exe, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn guard_record_names(profile_root: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(profile_root.join("guards")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn registry_adapter_publishes_server_guard_and_removes_it_on_clean_close() {
    let mut bench = Bench::new(go_registry_model_script(PermissionMode::Bypass));
    bench.spec.model = "opencode-go/deepseek-v4.1-flash".into();
    bench.spec.effort = String::new();
    bench.spec.permission_mode = "bypass".into();
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = root.path().join("store");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let profiles = GoProfiles::new(store);
    let profile = profiles
        .create(
            "adapter",
            &["opencode".to_owned()],
            true,
            true,
            b"SYNTHETIC-GO-KEY-ADAPTER-GUARD",
        )
        .unwrap_or_else(|error| panic!("create adapter profile: {}", error.code()));
    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .unwrap_or_else(|error| panic!("bind adapter profile: {}", error.code()));
    let profile_root = lease.profile_root().to_path_buf();
    write_registry_fake_wrapper(&bench, &profile_root, false);
    bench.adapter = bench
        .adapter
        .with_go_registry_profile(lease, vec!["opencode-go/deepseek-v4.1-flash".into()])
        .unwrap_or_else(|code| panic!("registry adapter opt-in failed: {code}"));
    let started = bench.start_ok().await;
    let names = guard_record_names(&profile_root);
    assert_eq!(
        names.len(),
        1,
        "registry server must hold one durable guard"
    );
    let record: Value = serde_json::from_slice(
        &std::fs::read(profile_root.join("guards").join(&names[0]))
            .expect("read server guard record"),
    )
    .expect("parse server guard record");
    assert_eq!(record["harness"], "opencode");
    assert_eq!(record["role"], "server");
    assert_eq!(record["state"], "published");
    assert_eq!(
        record["process_pid"].as_u64(),
        Some(u64::from(started.cli_pid))
    );
    assert_eq!(
        record["process_start_ticks"].as_u64(),
        Some(started.cli_start_ticks)
    );
    match profiles.rotate(
        &profile.account,
        &profile.binding_revision,
        true,
        true,
        true,
        b"SYNTHETIC-ROTATED-GO-KEY-ADAPTER-GUARD",
    ) {
        Ok(_) => panic!("rotation succeeded while registry server guard was live"),
        Err(error) => assert_eq!(error.code(), "go_profile_rotation_busy"),
    }
    bench.close(CloseMode::Graceful).await;
    assert!(
        guard_record_names(&profile_root).is_empty(),
        "clean close must remove server guard"
    );
    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            b"SYNTHETIC-ROTATED-GO-KEY-ADAPTER-GUARD",
        )
        .unwrap_or_else(|error| panic!("rotation after clean close: {}", error.code()));
    assert_ne!(rotated.binding_revision, profile.binding_revision);
}

struct ClearSpawnFault;

impl Drop for ClearSpawnFault {
    fn drop(&mut self) {
        canterlot_worker::adapter::opencode::process::clear_after_spawn_fault_hook();
    }
}

fn process_identity_running(pid: u32, start_ticks: u64) -> bool {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(end) = text.rfind(')') else {
        return false;
    };
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    let Some(state) = fields.first() else {
        return false;
    };
    let Some(actual) = fields.get(19).and_then(|value| value.parse::<u64>().ok()) else {
        return false;
    };
    !matches!(*state, "Z" | "X") && actual == start_ticks
}

fn wait_until_dead(pid: u32, ticks: u64) -> bool {
    for _ in 0..1_000_000 {
        if !process_identity_running(pid, ticks) {
            return true;
        }
        std::thread::yield_now();
    }
    false
}

#[tokio::test]
async fn registry_post_creation_spawn_error_keeps_prepared_guard_until_reboot() {
    let mut bench = Bench::new(go_registry_model_script(PermissionMode::Bypass));
    bench.spec.model = "opencode-go/deepseek-v4.1-flash".into();
    bench.spec.effort = String::new();
    bench.spec.permission_mode = "bypass".into();
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = root.path().join("store");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let profiles = GoProfiles::new(store);
    let profile = profiles
        .create(
            "ambiguous-spawn",
            &["opencode".to_owned()],
            true,
            true,
            b"SYNTHETIC-GO-KEY-AMBIGUOUS-SPAWN",
        )
        .unwrap_or_else(|error| panic!("create ambiguous profile: {}", error.code()));
    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .unwrap_or_else(|error| panic!("bind ambiguous profile: {}", error.code()));
    let profile_root = lease.profile_root().to_path_buf();
    write_registry_fake_wrapper(&bench, &profile_root, true);
    bench.adapter = bench
        .adapter
        .with_go_registry_profile(lease, vec!["opencode-go/deepseek-v4.1-flash".into()])
        .unwrap_or_else(|code| panic!("registry adapter opt-in failed: {code}"));
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
    let hook_capture = captured.clone();
    let _clear = ClearSpawnFault;
    canterlot_worker::adapter::opencode::process::set_after_spawn_fault_hook(move |pid, ticks| {
        *hook_capture.lock().expect("capture mutex") = Some((pid, ticks));
    });
    let result = tokio::time::timeout(WAIT, bench.adapter.start(&bench.spec, &bench.group))
        .await
        .expect("start timeout");
    match result {
        Err(AdapterError::StartFailed("cli_launch_failed")) => {}
        other => panic!("post-creation spawn fault must fail start: {other:?}"),
    }
    let (child_pid, child_ticks) = captured
        .lock()
        .expect("capture mutex")
        .take()
        .expect("spawn fault hook must observe created child");
    let child = canterlot_worker::containment::Member {
        pid: child_pid,
        start_ticks: child_ticks,
    };
    let child_alive = process_identity_running(child_pid, child_ticks);
    let signalled = child_alive
        && canterlot_worker::containment::signal_member(&child, rustix::process::Signal::KILL);
    let child_dead = !child_alive || wait_until_dead(child_pid, child_ticks);
    assert!(
        child_alive,
        "synthetic child must survive post-creation spawn failure"
    );
    assert!(
        signalled,
        "verified synthetic child signal must be delivered"
    );
    assert!(
        child_dead,
        "synthetic child must exit after verified signal"
    );
    let names = guard_record_names(&profile_root);
    assert_eq!(
        names.len(),
        1,
        "ambiguous post-creation spawn must keep one prepared guard"
    );
    let guard_path = profile_root.join("guards").join(&names[0]);
    let mut record: Value =
        serde_json::from_slice(&std::fs::read(&guard_path).expect("read ambiguous guard"))
            .expect("parse ambiguous guard");
    assert_eq!(record["harness"], "opencode");
    assert_eq!(record["role"], "server");
    assert_eq!(record["state"], "prepared");
    assert_eq!(record["process_pid"].as_u64(), Some(0));
    match profiles.rotate(
        &profile.account,
        &profile.binding_revision,
        true,
        true,
        true,
        b"SYNTHETIC-GO-KEY-AMBIGUOUS-ROTATE",
    ) {
        Ok(_) => panic!("rotation succeeded with prepared ambiguous guard"),
        Err(error) => assert_eq!(error.code(), "go_profile_rotation_busy"),
    }
    record["boot_id"] = json!("019a0000-0000-4000-8000-000000000001");
    std::fs::write(
        &guard_path,
        serde_json::to_vec(&record).expect("encode rebooted guard"),
    )
    .expect("rewrite guard boot id");
    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            b"SYNTHETIC-GO-KEY-AMBIGUOUS-REBOOT",
        )
        .unwrap_or_else(|error| panic!("reboot recovery rotation: {}", error.code()));
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    assert!(
        !guard_path.exists(),
        "rebooted prepared guard must be removed"
    );
}

#[tokio::test]
async fn go_model_switch_failure_rolls_back_pins_and_sends_no_input() {
    let script = with_go_session_reply(resumable(two_turns()).0, PermissionMode::Bypass);
    let mut bench = use_go_profile(Bench::new(script), "bypass");
    let started = bench.start_ok().await;
    let first = bench.input("FIRST-ROLLBACK-417");
    bench.accepted(&first).await;
    let _ = bench.until_finished(first.command_id).await;
    assert_eq!(bench.fake.pids(), vec![started.cli_pid]);
    let actual = bench.fake.session();
    let actual_path = format!("/api/session/{actual}");
    let initial_config_dir = bench
        .fake
        .entries()
        .into_iter()
        .rfind(|entry| entry["boot"] == true)
        .unwrap()["env"]["OPENCODE_CONFIG_DIR"]
        .clone();
    // Новый процесс после отказа читает сценарий с настоящим ID сессии, а не с записанным
    // идентификатором исходной записи: иначе resume-запросы не находят маршрут, а шаг
    // создания сессии останавливает курсор перед следующим вводом.
    let mut resume = two_turns();
    resume.steps.clear();
    resume.set_route(
        "GET",
        &actual_path,
        vec![go_session_reply(&actual, PermissionMode::Bypass)],
    );
    resume.set_route("PATCH", &actual_path, vec![reply_204()]);
    resume.set_route("POST", &format!("{actual_path}/model"), vec![reply_204()]);
    let recorded_next = "msg_go_next_417";
    let bind = [(recorded_next.to_owned(), "/id".to_owned())]
        .into_iter()
        .collect();
    resume.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("{actual_path}/prompt"),
        reply: live_reply(recorded_next),
        bind,
    });
    resume.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.inbox.enqueued",
                "data": {"inboxID": recorded_next, "sessionID": actual}}),
            json!({"type": "session.inbox.delivered",
                "data": {"inboxID": recorded_next, "sessionID": actual}}),
            json!({"type": "session.execution.started",
                "data": {"sessionID": actual}}),
            finish(&actual),
        ],
    });
    bench.fake.rewrite(resume);
    let flag = bench.fake.dir.path().join("fail-next-serve");
    let wrapper = std::fs::read_to_string(&bench.fake.exe).unwrap();
    std::fs::write(
        &bench.fake.exe,
        wrapper.replacen(
            "exec ",
            &format!(
                "if [ -f '{0}' ]; then rm '{0}'; exit 3; fi\nexec ",
                flag.display()
            ),
            1,
        ),
    )
    .unwrap();
    std::fs::write(&flag, "").unwrap();
    let prompts_before = prompts(&bench);
    let mark = bench.fake.requests().len();
    let failed_text = "FAILED-SWITCH-INPUT-417";
    let mut switch = bench.input(failed_text);
    switch.settings = Some(model_change(
        Some("opencode-go/subq-savant-1.4-free"),
        Some("default"),
    ));
    match bench.transmit(&switch).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(
            reason, "go_profile_model_switch_unsupported",
            "failed switch must reject before input"
        ),
        other => panic!("failed switch must reject: {other:?}"),
    }
    assert_eq!(
        prompts(&bench),
        prompts_before,
        "failed switch must not transmit the input"
    );
    let pids = bench.fake.pids();
    assert_eq!(
        pids.len(),
        1,
        "rollback must leave one controlled process: {pids:?}"
    );
    assert_ne!(
        pids[0], started.cli_pid,
        "rollback must replace the stopped process"
    );
    let rollback_requests = bench.since(mark);
    assert!(
        find_exact(&rollback_requests, "GET", &actual_path).is_some(),
        "rollback must resume the actual native session"
    );
    let patch = find_exact(&rollback_requests, "PATCH", &actual_path)
        .expect("rollback must restore rules on the actual session");
    assert_eq!(
        patch["body"]["permissions"],
        PermissionMode::Bypass.session_rules()
    );
    let model_post = find_exact(&rollback_requests, "POST", &format!("{actual_path}/model"))
        .expect("rollback must pin the previous model on the actual session");
    assert_eq!(
        model_post["body"]["model"],
        json!({"id": "deepseek-v4.1-flash", "providerID": "opencode-go"})
    );
    assert!(
        rollback_requests
            .iter()
            .all(|request| !request.to_string().contains(failed_text)),
        "failed switch input must not reach any server"
    );
    let last_boot = bench
        .fake
        .entries()
        .into_iter()
        .rfind(|entry| entry["boot"] == true)
        .unwrap();
    assert_ne!(
        last_boot["env"]["OPENCODE_CONFIG_DIR"], initial_config_dir,
        "new process generation must get a fresh private config dir"
    );
    let config_dir = PathBuf::from(last_boot["env"]["OPENCODE_CONFIG_DIR"].as_str().unwrap());
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(config_dir.join("opencode.json")).unwrap())
            .unwrap();
    assert_eq!(
        config["model"],
        json!("opencode-go/deepseek-v4.1-flash"),
        "rollback must pin the ordinary model to the previous target"
    );
    for agent in ["title", "compaction", "summary"] {
        assert_eq!(
            config["agents"][agent]["model"],
            json!("opencode-go/deepseek-v4.1-flash"),
            "rollback assistant pin {agent}"
        );
    }
    let next_text = "NEXT-AFTER-FAILED-417";
    let next = bench.input(next_text);
    bench.accepted(&next).await;
    let events = bench.until_finished(next.command_id).await;
    assert!(
        matches!(
            events.last(),
            Some(AdapterEvent::RunFinished {
                input_command_id,
                end: RunEnd::Completed,
                ..
            }) if *input_command_id == next.command_id
        ),
        "next input must complete after rollback"
    );
    let requests = bench.since(mark);
    let prompt_path = format!("{actual_path}/prompt");
    let prompt = find_exact(&requests, "POST", &prompt_path)
        .expect("next input must use the original actual session id");
    assert_eq!(prompt["body"]["text"], json!(next_text));
    let model_posts: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/model"))
        .collect();
    assert!(
        !model_posts.is_empty(),
        "rollback and continuation must pin the model"
    );
    for post in &model_posts {
        assert_eq!(
            post["path"],
            json!(format!("{actual_path}/model")),
            "model pin must use the actual session"
        );
        assert_eq!(
            post["body"]["model"],
            json!({"id": "deepseek-v4.1-flash", "providerID": "opencode-go"}),
            "every model pin must use the original target, not Savant"
        );
    }
    assert!(
        requests.iter().all(|request| !(request["method"] == "POST"
            && path_of(request).ends_with("/prompt")
            && request["body"]["text"] == json!(failed_text))),
        "failed switch input must never be sent"
    );
    let creates = bench
        .fake
        .requests()
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request) == "/api/session")
        .count();
    assert_eq!(creates, 1, "native chat must survive rollback");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn go_mode_change_failure_does_not_leave_hidden_wider_rules() {
    let mut bench = go_read_only_with_child(Reply {
        status: 500,
        ..Default::default()
    });
    bench.start_ok().await;
    let first = bench.input("FIRST-PERMISSION-417");
    bench.accepted(&first).await;
    let _ = bench.until_finished(first.command_id).await;
    let actual = bench.fake.session();
    let actual_path = format!("/api/session/{actual}");
    let mark = bench.fake.requests().len();
    let failed_text = "MODE-CHANGE-INPUT-417";
    let mut mode = bench.input(failed_text);
    mode.settings = Some(mode_change("bypass"));
    match bench.transmit(&mode).await {
        TransmitOutcome::Rejected(reason) => assert_eq!(
            reason, "settings_unavailable",
            "failed rule change must reject before input"
        ),
        other => panic!("failed rule change must reject: {other:?}"),
    }
    let failed_requests = bench.since(mark);
    let root_patch = find_exact(&failed_requests, "PATCH", &actual_path)
        .expect("root rules patch must reach the server");
    assert_eq!(
        root_patch["body"]["permissions"],
        PermissionMode::Bypass.session_rules(),
        "root patch widening permissions must be observed"
    );
    assert!(
        find_exact(
            &failed_requests,
            "PATCH",
            &format!("/api/session/{GO_CHILD_SESSION}"),
        )
        .is_some(),
        "failure must be on the child rules patch"
    );
    assert!(
        failed_requests
            .iter()
            .all(|request| !(request["method"] == "POST" && path_of(request).ends_with("/prompt"))),
        "rejected rule change input must not be sent"
    );
    let mut exited = false;
    while !exited {
        if let AdapterEvent::ProcessExited { .. } = bench.raw_event().await {
            exited = true;
        }
    }
    bench.fake.wait_gone().await;
    // Сервер уже расширил правила корня до bypass, и проверка правил должна это видеть.
    bench.fake.set_override(
        "GET",
        &actual_path,
        &json!({"data": {
            "id": actual,
            "model": {"id": "deepseek-v4.1-flash", "providerID": "opencode-go", "variant": "default"},
            "permissions": PermissionMode::Bypass.session_rules(),
        }}),
    );
    let next_text = "NEXT-PERMISSION-417";
    let next = bench.input(next_text);
    let outcome = bench.transmit(&next).await;
    let requests = bench.since(mark);
    let prompt_path = format!("{actual_path}/prompt");
    let sent_while_wider = requests
        .iter()
        .any(|request| request["method"] == "POST" && path_of(request) == prompt_path);
    assert!(
        !sent_while_wider,
        "subsequent input must not be sent while the root session still has wider bypass rules"
    );
    assert!(
        !matches!(outcome, TransmitOutcome::Accepted(_)),
        "input must not be accepted before the previous read-only rules are restored and verified"
    );
    bench.fake.wait_gone().await;
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn go_mode_change_success_keeps_process_and_sends_next_input() {
    let mut bench = go_read_only_with_child(reply_204());
    let started = bench.start_ok().await;
    let first = bench.input("FIRST-PERMISSION-SUCCESS-417");
    bench.accepted(&first).await;
    let _ = bench.until_finished(first.command_id).await;
    let actual = bench.fake.session();
    let actual_path = format!("/api/session/{actual}");
    let mark = bench.fake.requests().len();
    let next_text = "NEXT-PERMISSION-SUCCESS-417";
    let mut second = bench.input(next_text);
    second.settings = Some(mode_change("bypass"));
    bench.accepted(&second).await;
    let events = bench.until_finished(second.command_id).await;
    assert!(
        matches!(
            events.last(),
            Some(AdapterEvent::RunFinished {
                input_command_id,
                end: RunEnd::Completed,
                ..
            }) if *input_command_id == second.command_id
        ),
        "next input must complete after successful rules change"
    );
    let requests = bench.since(mark);
    assert!(
        find_exact(&requests, "PATCH", &actual_path).is_some(),
        "root rules patch must succeed on the actual session"
    );
    assert!(
        find_exact(
            &requests,
            "PATCH",
            &format!("/api/session/{GO_CHILD_SESSION}"),
        )
        .is_some(),
        "child rules patch must succeed"
    );
    let prompt = find_exact(&requests, "POST", &format!("{actual_path}/prompt"))
        .expect("next input must use the actual session");
    assert_eq!(
        prompt["body"]["text"],
        json!(format!("{READ_ONLY_EXIT_NOTE}\n\n{next_text}"))
    );
    assert_eq!(
        bench.fake.pids(),
        vec![started.cli_pid],
        "successful mode change must keep the controlled process"
    );
    bench.close(CloseMode::Graceful).await;
}

fn with_model_route(mut script: Script, replies: Vec<Reply>) -> Script {
    let session = session_of(&script);
    script.set_route("POST", &format!("/api/session/{session}/model"), replies);
    script
}

fn model_change(model: Option<&str>, effort: Option<&str>) -> SettingsChange {
    SettingsChange {
        model: model.map(str::to_owned),
        effort: effort.map(str::to_owned),
        ..Default::default()
    }
}

// Сервер принимает неизвестный вариант с 204 и падает только на ходе: проверка раньше него.

// Смены настроек на ходу: запросы модели и правил идут раньше ввода, лишнего нет.
// Один стенд на всю таблицу: ходы идут подряд, утверждения видят срез журнала.
#[tokio::test]
async fn settings_changes_go_before_the_input() {
    let refused_prompt = || {
        Some(Reply {
            status: 400,
            body: Some(json!({"_tag": "InvalidRequestError"})),
            ..Default::default()
        })
    };
    let failed = |status: u16| Reply {
        status,
        body: Some(json!({"_tag": "InternalError"})),
        ..Default::default()
    };
    let script = turns_script(vec![
        (None, TurnEnd::Succeeded),            // смена модели и усилия
        (None, TurnEnd::Succeeded),            // только усилие
        (None, TurnEnd::Succeeded),            // модель без вариантов
        (None, TurnEnd::Succeeded),            // та же модель
        (None, TurnEnd::Succeeded),            // следующий после отказа модели
        (None, TurnEnd::Succeeded),            // следующий после отказа правил
        (None, TurnEnd::Succeeded),            // та же мода
        (None, TurnEnd::Succeeded),            // смена моды
        (None, TurnEnd::Succeeded),            // первая смена в read_only
        (None, TurnEnd::Succeeded),            // вторая без смены
        (None, TurnEnd::Succeeded),            // смена на владельца
        (None, TurnEnd::Succeeded),            // возврат в bypass
        (None, TurnEnd::Succeeded),            // следующий после отказа моды
        (refused_prompt(), TurnEnd::Rejected), // отказ хаба в приёме
        (None, TurnEnd::Succeeded),            // следующий после отказа хаба
        (refused_prompt(), TurnEnd::Rejected), // отказ смены на владельца
    ]);
    let script = with_model_route(
        script,
        vec![
            reply_204(),
            reply_204(),
            reply_204(),
            failed(500),
            reply_204(),
            reply_204(),
            reply_204(),
        ],
    );
    let script = with_rules_route(
        script,
        vec![
            failed(500),
            reply_204(),
            reply_204(),
            reply_204(),
            reply_204(),
            reply_204(),
            failed(500),
            reply_204(),
            reply_204(),
            reply_204(),
            reply_204(),
            reply_204(),
        ],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;

    // Неизвестные модель и мода отбиваются проверкой, до сервера не доходит.
    for (model, effort) in [
        (Some("fake/other"), None),
        (None, Some("ultra")),
        (Some("opencode/big-pickle"), Some("high")),
    ] {
        let mut input = bench.input("x");
        input.settings = Some(model_change(model, effort));
        assert_eq!(
            bench.adapter.validate_transmission(&input),
            Err("settings_unavailable"),
            "{model:?} {effort:?}"
        );
    }
    let mut unknown = bench.input("x");
    unknown.settings = Some(mode_change("yolo"));
    assert_eq!(
        bench.adapter.validate_transmission(&unknown),
        Err("settings_unavailable")
    );

    // Смена модели и усилия: запрос раньше ввода, вариант вместе с моделью.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(model_change(Some("opencode/flint-40b-free"), Some("max")));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let requests = bench.since(mark);
    let model = position(&requests, "POST", "/model");
    assert!(model < position(&requests, "POST", "/prompt"));
    assert_eq!(
        requests[model]["body"],
        json!({"model": {"id": "flint-40b-free", "providerID": "opencode", "variant": "max"}})
    );

    // Только усилие: модель остаётся текущей.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(model_change(None, Some("low")));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let requests = bench.since(mark);
    assert_eq!(
        requests[position(&requests, "POST", "/model")]["body"],
        json!({"model": {"id": "flint-40b-free", "providerID": "opencode", "variant": "low"}})
    );

    // У модели без вариантов усилие каталога условное, серверу оно не передаётся.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(model_change(Some("opencode/big-pickle"), Some("default")));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let requests = bench.since(mark);
    assert_eq!(
        requests[position(&requests, "POST", "/model")]["body"],
        json!({"model": {"id": "big-pickle", "providerID": "opencode"}})
    );

    // Та же модель: запросов нет.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(model_change(Some("opencode/big-pickle"), Some("default")));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    assert!(
        bench
            .since(mark)
            .iter()
            .all(|request| !path_of(request).ends_with("/model"))
    );

    // Отказ в смене модели: ввод не уходит, следующий возвращает то, что считает хаб.
    let mark = bench.fake.requests().len();
    let mut refused = bench.input("x");
    refused.settings = Some(SettingsChange {
        permission_mode: Some("ask".into()),
        ..model_change(Some("opencode/flint-40b-free"), Some("max"))
    });
    assert!(matches!(
        bench.transmit(&refused).await,
        TransmitOutcome::Rejected(reason) if reason == "settings_unavailable"
    ));
    let next = bench.input("y");
    bench.accepted(&next).await;
    bench.until_finished(next.command_id).await;
    let requests = bench.since(mark);
    let models: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/model"))
        .map(|request| request["body"]["model"]["id"].clone())
        .collect();
    // Отказ не сменил модель: следующий ввод возвращает ту, что была до отказа.
    assert_eq!(models, [json!("flint-40b-free"), json!("big-pickle")]);
    assert!(requests.iter().all(|request| request["method"] != "PATCH"));

    // Отказ в правилах: модель уже сменена, следующий ввод чинит обе настройки.
    let mark = bench.fake.requests().len();
    let mut refused = bench.input("x");
    refused.settings = Some(SettingsChange {
        permission_mode: Some("ask".into()),
        ..model_change(Some("opencode/flint-40b-free"), Some("max"))
    });
    assert!(matches!(
        bench.transmit(&refused).await,
        TransmitOutcome::Rejected(reason) if reason == "settings_unavailable"
    ));
    let next = bench.input("y");
    bench.accepted(&next).await;
    bench.until_finished(next.command_id).await;
    let requests = bench.since(mark);
    let models: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/model"))
        .map(|request| request["body"]["model"]["id"].clone())
        .collect();
    // Отказ в правилах не откатил модель: следующий ввод возвращает её назад.
    assert_eq!(models, [json!("flint-40b-free"), json!("big-pickle")]);
    let effects: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "PATCH")
        .map(|request| request["body"]["permissions"][0]["effect"].clone())
        .collect();
    assert_eq!(effects, [json!("ask"), json!("allow")]);

    // Та же мода: правил нет.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(mode_change("bypass"));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    assert!(
        bench
            .since(mark)
            .iter()
            .all(|request| request["method"] != "PATCH")
    );

    // Смена моды: новые правила раньше ввода.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("два");
    input.settings = Some(mode_change("ask"));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let requests = bench.since(mark);
    let patches: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "PATCH")
        .collect();
    assert_eq!(patches.len(), 1, "{requests:?}");
    assert_eq!(patches[0]["body"]["permissions"][0]["effect"], "ask");
    assert!(position(&requests, "PATCH", "") < position(&requests, "POST", "/prompt"));

    // Смена в read_only и обратно: напоминание не добавляется, ввод идёт как набран.
    let mark = bench.fake.requests().len();
    let mut first = bench.input("раз");
    first.settings = Some(mode_change("read_only"));
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;
    let second = bench.input("два");
    bench.accepted(&second).await;
    bench.until_finished(second.command_id).await;
    let requests = bench.since(mark);
    assert_eq!(prompt_texts(&requests), ["раз", "два"]);
    assert_eq!(
        requests[position(&requests, "PATCH", "")]["body"]["permissions"][0]["effect"],
        json!("deny")
    );

    // Смена на владельца снимает правила пустым списком.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(mode_change("owner"));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let requests = bench.since(mark);
    assert_eq!(
        requests[position(&requests, "PATCH", "")]["body"],
        json!({"permissions": []})
    );

    // Возврат в bypass для следующих случаев.
    let mut input = bench.input("reset");
    input.settings = Some(mode_change("bypass"));
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;

    // Правила не применились: ввод не уходит, следующий применяет их снова.
    let mark = bench.fake.requests().len();
    let mut refused = bench.input("x");
    refused.settings = Some(mode_change("ask"));
    assert!(matches!(
        bench.transmit(&refused).await,
        TransmitOutcome::Rejected(reason) if reason == "settings_unavailable"
    ));
    let next = bench.input("y");
    bench.accepted(&next).await;
    bench.until_finished(next.command_id).await;
    let requests = bench.since(mark);
    let patches: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "PATCH")
        .collect();
    assert_eq!(patches.len(), 2, "{requests:?}");
    assert!(position(&requests, "PATCH", "") < position(&requests, "POST", "/prompt"));

    // Отказ хаба в приёме оставляет прежнюю моду: следующий ввод не ждёт сервер.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(mode_change("ask"));
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Rejected(reason) if reason == "InvalidRequestError"
    ));
    let next = bench.input("y");
    let _ = bench.transmit(&next).await;
    bench.until_finished(next.command_id).await;
    let effects: Vec<_> = bench
        .since(mark)
        .iter()
        .filter(|request| request["method"] == "PATCH")
        .map(|request| request["body"]["permissions"][0]["effect"].clone())
        .collect();
    assert_eq!(effects, [json!("ask"), json!("allow")]);

    // Отказ смены на владельца тоже возвращается сразу, без ожидания сервера.
    let mark = bench.fake.requests().len();
    let mut input = bench.input("x");
    input.settings = Some(mode_change("owner"));
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Rejected(reason) if reason == "InvalidRequestError"
    ));
    let bodies: Vec<_> = bench
        .since(mark)
        .iter()
        .filter(|request| request["method"] == "PATCH")
        .map(|request| request["body"]["permissions"].clone())
        .collect();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(
        bodies[0],
        json!([]),
        "правила владельца снимаются пустым списком"
    );
    assert_eq!(
        bodies[1][0]["effect"],
        json!("allow"),
        "отказ вернул моду bypass"
    );
    bench.close(CloseMode::Graceful).await;
}

// Смена модели и усилия: запрос раньше ввода, вариант вместе с моделью.

// Только усилие: модель остаётся текущей.

// У модели без вариантов усилие каталога условное, серверу оно не передаётся.

// Отказ в смене: ввод не уходит, следующий ввод возвращает то, что считает текущим хаб.

fn catalog_reply(models: Value) -> Reply {
    Reply {
        body: Some(json!({"data": models})),
        ..Default::default()
    }
}

/// Модели записи `models` и настоящие записи Go: `evidence/opencode/live/catalog.jsonl`.
fn recorded_catalog() -> Vec<Value> {
    let mut models: Vec<Value> = Script::default()
        .with_recorded_models()
        .route("GET", "/api/model")
        .unwrap()
        .replies[0]
        .body
        .as_ref()
        .unwrap()["data"]
        .as_array()
        .unwrap()
        .clone();
    let go = std::fs::read_to_string(evidence_path("live/catalog")).unwrap();
    models.extend(go.lines().filter_map(|line| {
        let record: Value = serde_json::from_str(line).unwrap();
        (record["dir"] == "http_in").then(|| record["data"].clone())
    }));
    models
}

fn verified_cli() -> Script {
    Script {
        version: "opencode v2.1.4".into(),
        ..Default::default()
    }
}

async fn discovered(script: Script, providers: &[&str]) -> Result<Vec<ModelEntry>, DiscoverError> {
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        providers: providers.iter().map(|name| (*name).to_owned()).collect(),
        ..Default::default()
    };
    let found = tokio::time::timeout(WAIT, discover(&cfg, &data))
        .await
        .expect("discover must finish");
    fake.wait_gone().await;
    found.map(|catalog| catalog.models)
}

// Решение 2: в каталоге Go и явно включённые провайдеры, идентификатор с провайдером.
#[tokio::test]
async fn discover_lists_go_and_the_enabled_providers() {
    let mut script = verified_cli();
    script.set_route(
        "GET",
        "/api/model",
        vec![catalog_reply(Value::Array(recorded_catalog()))],
    );
    script.set_route(
        "GET",
        "/api/model/default",
        vec![Reply {
            body: Some(json!({"data": {"id": "fake-1", "providerID": "fake"}})),
            ..Default::default()
        }],
    );
    let models = discovered(script.clone(), &["fake"]).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "fake/fake-1",
            "opencode-go/mimo-v2.6-pro",
            "opencode-go/muse-spark-1.3-contributor",
            "opencode-go/glm-5.3",
        ]
    );
    assert_eq!(models[0].efforts, ["low", "medium", "high"]);
    assert_eq!(models[1].efforts, ["default"], "a model without variants");
    assert_eq!(models[3].images, Some(false));
    let muse = &models[2];
    assert_eq!(muse.title, "Muse Spark 1.3 Contributor");
    assert_eq!(muse.efforts, ["minimal", "low", "medium", "high", "xhigh"]);
    assert_eq!(muse.images, Some(true));
    assert_eq!(muse.context_window, Some(1_048_576));
    let only_go = discovered(script, &[]).await.unwrap();
    assert_eq!(only_go.len(), 3);
    assert!(
        only_go
            .iter()
            .all(|model| model.id.starts_with("opencode-go/"))
    );
}

fn wave(models: &[(&str, &str)]) -> Reply {
    catalog_reply(Value::Array(
        models
            .iter()
            .map(|(provider, id)| json!({"providerID": provider, "id": id, "name": id}))
            .collect(),
    ))
}

/// 2.4.1 после первой сессии: `/api/model` наполняется волнами, ответы идут по опросам.
/// Возвращает каталог и число запросов `GET /api/model`.
async fn discovered_lazily(waves: Vec<Reply>) -> (Vec<ModelEntry>, usize) {
    let (models, polls, _) = discovered_lazily_with(&["opencode"], Go::Unknown, waves).await;
    (models, polls)
}

/// Откуда проба знает, что Go стоит ждать.
enum Go {
    Unknown,
    /// Пометка в каталоге данных: последний принятый каталог был с Go.
    Remembered,
    /// Каталог с Go сейчас в памяти воркера (повторная проба).
    InMemory,
}

async fn discovered_lazily_with(
    providers: &[&str],
    go: Go,
    waves: Vec<Reply>,
) -> (Vec<ModelEntry>, usize, usize) {
    discovered_lazily_with_version("opencode v2.4.1", providers, go, waves).await
}

async fn discovered_lazily_with_version(
    version: &str,
    providers: &[&str],
    go: Go,
    waves: Vec<Reply>,
) -> (Vec<ModelEntry>, usize, usize) {
    let mut script = Script {
        version: version.into(),
        ..Default::default()
    };
    script.set_route("GET", "/api/model", waves);
    script.set_route(
        "POST",
        "/api/session",
        vec![Reply {
            body: Some(json!({"data": {"id": "ses_probe"}})),
            ..Default::default()
        }],
    );
    script.set_route("DELETE", "/api/session/ses_probe", vec![reply_204()]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        providers: providers.iter().map(|name| (*name).to_owned()).collect(),
        provider_models: [(
            "opencode".to_owned(),
            vec!["*-free".to_owned(), "big-pickle".to_owned()],
        )]
        .into(),
        ..Default::default()
    };
    if matches!(go, Go::Remembered) {
        std::fs::create_dir_all(&data).unwrap();
        let last = ModelEntry {
            id: "opencode-go/last".to_owned(),
            title: "last".to_owned(),
            efforts: Vec::new(),
            images: None,
            context_window: None,
            free: None,
        };
        remember_go(&data, &[last]).unwrap();
    }
    let in_memory = matches!(go, Go::InMemory);
    let found = tokio::time::timeout(WAIT, discover_with_cache(&cfg, &data, None, in_memory))
        .await
        .expect("discover must finish")
        .unwrap();
    fake.wait_gone().await;
    let requests = fake.requests();
    let polls = requests
        .iter()
        .filter(|request| request["method"] == "GET" && path_of(request) == "/api/model")
        .count();
    let creates = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request) == "/api/session")
        .count();
    (found.models, polls, creates)
}

fn ids(models: &[ModelEntry]) -> Vec<&str> {
    let mut ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    ids.sort_unstable();
    ids
}

// Вход аккаунтом в 2.4.1: первая волна — одни `opencode` (с моделями Go под этим же
// провайдером), Go приходит следующей. Проба не должна останавливаться на первой.
#[tokio::test]
async fn lazy_discover_waits_for_the_go_wave() {
    let first = [
        ("opencode", "big-pickle"),
        ("opencode", "hy4-flash-free"),
        ("opencode", "muse-spark-1.3-contributor"),
        ("opencode", "deepseek-v4.1-flash"),
    ];
    let settled = [
        ("opencode", "big-pickle"),
        ("opencode", "hy4-flash-free"),
        ("opencode-go", "muse-spark-1.3-contributor"),
        ("opencode-go", "deepseek-v4.1-flash"),
    ];
    let with_extra = [settled.as_slice(), &[("strata", "qwen3.8-coder")]].concat();
    let (models, _) = discovered_lazily(vec![
        wave(&[]),
        wave(&first),
        wave(&settled),
        wave(&with_extra),
    ])
    .await;
    assert_eq!(
        ids(&models),
        [
            "opencode-go/deepseek-v4.1-flash",
            "opencode-go/muse-spark-1.3-contributor",
            "opencode/big-pickle",
            "opencode/hy4-flash-free",
        ]
    );
}

// Под нагрузкой Go приходит позже затишья после первой волны. Каждый опрос идёт не чаще
// раза в 100 мс, так что двадцать повторов первой волны держат список около двух секунд.
fn late_go_wave() -> Vec<Reply> {
    let first = [("opencode", "big-pickle")];
    let settled = [
        ("opencode", "big-pickle"),
        ("opencode-go", "deepseek-v4.1-flash"),
    ];
    let mut waves = vec![wave(&[])];
    waves.extend(std::iter::repeat_with(|| wave(&first)).take(20));
    waves.push(wave(&settled));
    waves
}

#[tokio::test]
async fn lazy_discover_waits_for_a_late_go_wave_when_go_was_there_before() {
    for go in [Go::Remembered, Go::InMemory] {
        let (models, _, _) = discovered_lazily_with(&["opencode"], go, late_go_wave()).await;
        assert_eq!(
            ids(&models),
            ["opencode-go/deepseek-v4.1-flash", "opencode/big-pickle"]
        );
    }
}

// Первая волна уже непустая, но Go в ней ещё нет: проба ждёт его обычным опросом,
// временная сессия не нужна — список уже поднят, осталось дождаться волны Go.
#[tokio::test]
async fn lazy_discover_waits_for_go_after_a_nonempty_first_wave() {
    let first = [("opencode", "big-pickle")];
    let settled = [
        ("opencode", "big-pickle"),
        ("opencode-go", "deepseek-v4.1-flash"),
    ];
    for go in [Go::Remembered, Go::InMemory] {
        let (models, polls, creates) =
            discovered_lazily_with(&["opencode"], go, vec![wave(&first), wave(&settled)]).await;
        assert_eq!(
            ids(&models),
            ["opencode-go/deepseek-v4.1-flash", "opencode/big-pickle"]
        );
        assert_eq!(creates, 0, "a nonempty first wave needs no probe session");
        assert_eq!(polls, 2, "the second wave arrived at once");
    }
}

// Ленивая волна моделей Go нужна и на проверенных 2.4.1/2.4.6, и на 2.6.0,
// и на непроверенной более новой версии.
#[tokio::test]
async fn lazy_discover_waits_for_go_on_supported_and_untested_newer_versions() {
    let first = [("opencode", "big-pickle")];
    let settled = [
        ("opencode", "big-pickle"),
        ("opencode-go", "deepseek-v4.1-flash"),
    ];
    for version in [
        "opencode v2.4.1",
        "opencode v2.4.6",
        "opencode v2.6.0",
        "opencode v2.6.1",
        "opencode v2.6.3",
        "opencode v2.6.7",
        "opencode v2.7.0",
    ] {
        let (models, polls, creates) = discovered_lazily_with_version(
            version,
            &["opencode"],
            Go::InMemory,
            vec![wave(&first), wave(&settled)],
        )
        .await;
        assert_eq!(
            ids(&models),
            ["opencode-go/deepseek-v4.1-flash", "opencode/big-pickle"],
            "{version}"
        );
        assert_eq!(
            creates, 0,
            "{version}: no probe session for a nonempty wave"
        );
        assert_eq!(polls, 2, "{version}: second wave accepted at once");
    }
}

// Без прежнего Go непустая первая волна принимается сразу: ждать волну некого.
#[tokio::test]
async fn lazy_discover_accepts_a_nonempty_first_wave_when_go_is_not_expected() {
    let first = [("opencode", "big-pickle")];
    let (models, polls, creates) =
        discovered_lazily_with(&["opencode"], Go::Unknown, vec![wave(&first)]).await;
    assert_eq!(ids(&models), ["opencode/big-pickle"]);
    assert_eq!(creates, 0);
    assert_eq!(polls, 1, "the first wave was accepted without polling");
}

// Машину без Go проба не задерживает: без пометки хватает затишья списка, и берётся
// осевший список, а не промежуточный.
#[tokio::test]
async fn lazy_discover_without_go_ends_once_the_list_is_quiet() {
    let first = [
        ("opencode", "big-pickle"),
        ("opencode", "hy4-flash-free"),
        ("opencode", "flint-40b-free"),
    ];
    let settled = [("opencode", "big-pickle"), ("opencode", "hy4-flash-free")];
    let (models, polls) = discovered_lazily(vec![wave(&[]), wave(&first), wave(&settled)]).await;
    assert_eq!(
        ids(&models),
        ["opencode/big-pickle", "opencode/hy4-flash-free"]
    );
    // Опрос раз в 100 мс: до срока в 5 с было бы около пятидесяти запросов.
    assert!(polls < 30, "{polls} polls: the probe ran into its deadline");
}

// Go уже здесь, а перечисленный провайдер без входа не придёт: проба кончается после
// затишья, а не по сроку, и берёт осевший список, а не промежуточный.
#[tokio::test]
async fn lazy_discover_with_go_ends_once_the_list_is_quiet() {
    let first = [
        ("opencode", "big-pickle"),
        ("opencode", "flint-40b-free"),
        ("opencode-go", "deepseek-v4.1-flash"),
    ];
    let settled = [
        ("opencode", "big-pickle"),
        ("opencode-go", "deepseek-v4.1-flash"),
    ];
    let (models, polls, _) = discovered_lazily_with(
        &["opencode", "anthropic"],
        Go::Remembered,
        vec![wave(&[]), wave(&first), wave(&settled)],
    )
    .await;
    assert_eq!(
        ids(&models),
        ["opencode-go/deepseek-v4.1-flash", "opencode/big-pickle"]
    );
    // Опрос раз в 100 мс: до срока в 30 с было бы около трёхсот запросов.
    assert!(
        polls < 100,
        "{polls} polls: the probe ran into its deadline"
    );
}

// Go был, а теперь не пришёл: проба ждёт его до конца срока, но каталог получает —
// общий срок пробы длиннее ожидания волн. Тест идёт эти полминуты по-настоящему.
#[tokio::test]
async fn lazy_discover_expecting_go_still_delivers_the_catalog_at_the_deadline() {
    let settled = [("opencode", "big-pickle"), ("opencode", "hy4-flash-free")];
    let (models, polls, _) = discovered_lazily_with(
        &["opencode"],
        Go::Remembered,
        vec![wave(&[]), wave(&settled)],
    )
    .await;
    assert_eq!(
        ids(&models),
        ["opencode/big-pickle", "opencode/hy4-flash-free"]
    );
    assert!(
        polls > 30,
        "{polls} polls: the quiet list ended the wait for Go"
    );
}

/// Настоящий ответ `GET /api/model`, пока плагины владельца не активировались:
/// `evidence/opencode/live/plugins_503.jsonl`. Сервер ждёт их 5 с и отвечает этим.
fn plugins_activating() -> Reply {
    Reply {
        status: 503,
        body: Some(json!({
            "_tag": "ServiceUnavailableError",
            "message": "Location plugins did not finish activating",
            "service": "plugin",
        })),
        ..Default::default()
    }
}

// Смоук: перезапуск воркера с плагином владельца убрал харнесс из каталога до следующего старта.
#[tokio::test]
async fn discover_waits_out_the_activation_of_plugins() {
    let mut script = verified_cli();
    script.set_route(
        "GET",
        "/api/model",
        vec![
            plugins_activating(),
            catalog_reply(Value::Array(recorded_catalog())),
        ],
    );
    let models = discovered(script, &[]).await.unwrap();
    assert_eq!(models.len(), 3);
}

// Иначе ход идёт без окна контекста, вариантов и признака картинок, и молча.
#[tokio::test]
async fn start_waits_out_the_activation_of_plugins_for_the_model_list() {
    let mut script = ready();
    let models = script.route("GET", "/api/model").unwrap().replies.clone();
    script.set_route(
        "GET",
        "/api/model",
        [vec![plugins_activating()], models].concat(),
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("say hello");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let AdapterEvent::RunFinished {
        context_window_tokens,
        ..
    } = events.last().unwrap()
    else {
        unreachable!();
    };
    assert_eq!(*context_window_tokens, 200_000);
    bench.close(CloseMode::Graceful).await;
}

// Без подписки каталог пуст, но харнесс виден: `[opencode]` настроен.
#[tokio::test]
async fn discover_without_available_models_is_not_a_failure() {
    let mut script = verified_cli();
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    assert_eq!(discovered(script, &[]).await.unwrap(), []);
}

#[tokio::test]
async fn discover_of_a_dead_server_hides_the_harness() {
    let mut script = verified_cli();
    script.ready.exit = Some(1);
    assert!(matches!(
        discovered(script, &[]).await,
        Err(DiscoverError::Catalog)
    ));
}

// Проверка при старте воркера пишет только в каталоги canterlot.
#[tokio::test]
async fn discover_keeps_the_probe_inside_canterlot_data() {
    let mut script = verified_cli();
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    // `--version` тоже заводит каталоги и журнал: обёртка видит окружение обоих запусков.
    let seen = fake.dir.path().join("seen");
    let wrapper = fake.dir.path().join("wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"$XDG_DATA_HOME\" >> '{}'\nexec '{}' \"$@\"\n",
            seen.display(),
            fake.exe.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = OpenCodeConfig {
        executable: wrapper,
        ..Default::default()
    };
    discover(&cfg, &data).await.unwrap();
    fake.wait_gone().await;
    let expected = data.join("opencode/data");
    let runs: Vec<String> = std::fs::read_to_string(seen)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        runs,
        [expected.to_str().unwrap(), expected.to_str().unwrap()]
    );
    let boot = fake.boot();
    assert_eq!(
        boot["env"]["XDG_DATA_HOME"],
        data.join("opencode/data").to_str().unwrap()
    );
    assert_eq!(
        boot["env"]["XDG_STATE_HOME"],
        data.join("opencode/state").to_str().unwrap()
    );
    assert_eq!(boot["password_set"], true);
    assert!(
        fake.requests()
            .iter()
            .all(|request| request["authorized"] == true)
    );
}

// Каталог команд и навыков тоже поднимает сервер на общей базе.
#[tokio::test]
async fn slash_catalog_probe_suppresses_side_effect_plugins_on_verified_versions() {
    let mut script = Script {
        version: "opencode v2.4.6".into(),
        ..Default::default()
    };
    script.set_route(
        "GET",
        "/api/command",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/api/skill",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    assert_eq!(
        catalog_probe(&cfg, &data, "opencode v2.4.6").await,
        Some(Vec::new())
    );
    fake.wait_gone().await;
    let content: Value = serde_json::from_str(
        fake.boot()["env"]["OPENCODE_CONFIG_CONTENT"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        content,
        json!({"plugins": ["-opencode.fork-notice", "-opencode.goal"]})
    );
}

#[tokio::test]
async fn slash_catalog_probe_guards_cross_session_on_2_6() {
    let mut script = Script {
        version: "opencode v2.6.0".into(),
        ..Default::default()
    };
    script.set_route(
        "GET",
        "/api/command",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/api/skill",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    assert_eq!(catalog_probe(&cfg, &data, "2.6.0").await, Some(Vec::new()));
    fake.wait_gone().await;
    let content: Value = serde_json::from_str(
        fake.boot()["env"]["OPENCODE_CONFIG_CONTENT"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        content,
        json!({
            "plugins": [
                "-opencode.fork-notice",
                "-opencode.goal",
                "-opencode.tool.cross-session"
            ],
            "experimental": {"subagent_depth": 1}
        })
    );
}

#[tokio::test]
async fn slash_catalog_probe_leaves_pre_2_4_1_without_layer() {
    let mut script = verified_cli();
    script.set_route(
        "GET",
        "/api/command",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/api/skill",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    assert_eq!(catalog_probe(&cfg, &data, "2.1.4").await, Some(Vec::new()));
    fake.wait_gone().await;
    assert!(fake.boot()["env"].get("OPENCODE_CONFIG_CONTENT").is_none());
}

fn catalog_session_only() -> Script {
    let mut script = session_only();
    script.version = "opencode v2.4.6".into();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.4.6", "pid": "$PID"})),
            ..Default::default()
        }],
    );
    script
}

fn catalog_request(bench: &Bench) -> RequestSessionCatalog {
    RequestSessionCatalog {
        request_id: Uuid::now_v7().to_string(),
        conversation_id: Uuid::now_v7().to_string(),
        execution_id: bench.spec.execution_id.to_string(),
        execution_generation: bench.spec.generation,
        harness: "opencode".into(),
    }
}

async fn live_catalog_reply(
    bench: &mut Bench,
    handle: &mut SessionCatalogHandle,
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
    .expect("live opencode catalog reply timed out")
}

fn opencode_catalog_response(cwd: &std::path::Path, rows: Vec<Value>) -> Value {
    json!({"location": {"directory": cwd.to_str().unwrap()}, "data": rows})
}

#[tokio::test]
async fn live_catalog_lists_verified_project_skills_without_prompting() {
    let mut bench = Bench::new(catalog_session_only());
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let skill_dir = cwd.join(".opencode/skills/p168-review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), b"P168-BODY-review\n").unwrap();
    let rows = vec![
        json!({
            "id": "opencode", "name": "opencode",
            "description": "builtin", "path": "skill://opencode/SKILL.md",
            "content": "builtin body",
        }),
        json!({
            "id": "p168-review", "name": "p168-visible",
            "description": "P168-DESC-review", "path": skill_dir.join("SKILL.md"),
            "content": "P168-BODY-review\n",
        }),
        json!({
            "id": "p168-global", "name": "p168-global",
            "description": "global", "path": "/synthetic/global/skills/p168-global/SKILL.md",
            "content": "global body",
        }),
    ];
    bench
        .fake
        .set_override("GET", "/api/skill", &opencode_catalog_response(&cwd, rows));
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request.clone());

    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
    assert_eq!(reply.request.as_ref(), Some(&request));
    let names: Vec<&str> = reply
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["p168-visible"]);
    assert_eq!(
        reply.entries[0].kind,
        SessionCatalogEntryKind::OpencodeProjectSkill as i32
    );
    let requests = bench.fake.requests();
    let skill_requests: Vec<&Value> = requests
        .iter()
        .filter(|request| request["method"] == "GET" && request["path"] == "/api/skill")
        .collect();
    assert_eq!(skill_requests.len(), 1);
    let query = skill_requests[0]["query"].as_str().unwrap();
    assert!(query.starts_with("location%5Bdirectory%5D="), "{query}");
    assert!(
        requests
            .iter()
            .all(|request| !path_of(request).contains("/prompt"))
    );
    assert!(
        requests
            .iter()
            .all(|request| !path_of(request).contains("/command"))
    );
    assert!(
        requests
            .iter()
            .all(|request| !path_of(request).contains("/experimental"))
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_waits_for_correlated_event_before_ready_empty() {
    let base = catalog_session_only();
    let mut bench = Bench::new(base);
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let skill_dir = cwd.join(".opencode/skills/p168-review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), b"P168-BODY-review\n").unwrap();
    let mut script = catalog_session_only();
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: "/api/skill".into(),
        reply: Reply {
            body: Some(opencode_catalog_response(&cwd, Vec::new())),
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
            "data": {},
        })],
    });
    script.set_route(
        "GET",
        "/api/skill",
        vec![Reply {
            body: Some(opencode_catalog_response(
                &cwd,
                vec![json!({
                    "id": "p168-review", "name": "p168-review",
                    "description": "P168-DESC-review",
                    "path": skill_dir.join("SKILL.md"),
                    "content": "P168-BODY-review\n",
                })],
            )),
            ..Default::default()
        }],
    );
    bench.fake.rewrite(script);
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request.clone());
    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
    let names: Vec<&str> = reply
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["p168-review"]);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_concurrent_request_is_busy_until_reply() {
    let base = catalog_session_only();
    let mut bench = Bench::new(base);
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let skill_dir = cwd.join(".opencode/skills/p168-review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), b"P168-BODY-review\n").unwrap();
    let mut script = catalog_session_only();
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: "/api/skill".into(),
        reply: Reply {
            body: Some(opencode_catalog_response(
                &cwd,
                vec![json!({
                    "id": "p168-review", "name": "p168-review",
                    "description": "P168-DESC-review",
                    "path": skill_dir.join("SKILL.md"),
                    "content": "P168-BODY-review\n",
                })],
            )),
            stall_ms: 200,
            ..Default::default()
        },
        bind: Default::default(),
    });
    bench.fake.rewrite(script);
    bench.start_ok().await;
    let first = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(first.clone());
    let second = catalog_request(&bench);
    let mut second_handle = bench.adapter.request_session_catalog(second.clone());
    let refused = second_handle.try_take().expect("second request answered");
    assert_eq!(refused.status, SessionCatalogStatus::Busy as i32);
    assert_eq!(refused.request.as_ref(), Some(&second));
    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
    assert_eq!(reply.request.as_ref(), Some(&first));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_event_during_final_read_refuses_stale_names() {
    let base = catalog_session_only();
    let mut bench = Bench::new(base);
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let skill_dir = cwd.join(".opencode/skills/p168-review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), b"P168-BODY-review\n").unwrap();
    let mut script = catalog_session_only();
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: "/api/skill".into(),
        reply: Reply {
            body: Some(opencode_catalog_response(
                &cwd,
                vec![json!({
                    "id": "p168-review", "name": "p168-review",
                    "description": "P168-DESC-review",
                    "path": skill_dir.join("SKILL.md"),
                    "content": "P168-BODY-review\n",
                })],
            )),
            stall_ms: 200,
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
            "data": {},
        })],
    });
    bench.fake.rewrite(script);
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request);
    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
    assert!(reply.entries.is_empty());
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_event_during_bounded_second_read_refuses_stale_names() {
    let base = catalog_session_only();
    let mut bench = Bench::new(base);
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let skill_dir = cwd.join(".opencode/skills/p168-review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), b"P168-BODY-review\n").unwrap();
    let mut script = catalog_session_only();
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: "/api/skill".into(),
        reply: Reply {
            body: Some(opencode_catalog_response(&cwd, Vec::new())),
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
            "data": {},
        })],
    });
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: "/api/skill".into(),
        reply: Reply {
            body: Some(opencode_catalog_response(
                &cwd,
                vec![json!({
                    "id": "p168-review", "name": "p168-review",
                    "description": "P168-DESC-review",
                    "path": skill_dir.join("SKILL.md"),
                    "content": "P168-BODY-review\n",
                })],
            )),
            stall_ms: 200,
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
            "data": {},
        })],
    });
    bench.fake.rewrite(script);
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request);
    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
    assert!(reply.entries.is_empty());
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_event_during_first_read_preserves_cold_initialization() {
    let base = catalog_session_only();
    let mut bench = Bench::new(base);
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let skill_dir = cwd.join(".opencode/skills/p168-review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), b"P168-BODY-review\n").unwrap();
    let mut script = catalog_session_only();
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: "/api/skill".into(),
        reply: Reply {
            body: Some(opencode_catalog_response(&cwd, Vec::new())),
            stall_ms: 200,
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
            "data": {},
        })],
    });
    script.set_route(
        "GET",
        "/api/skill",
        vec![Reply {
            body: Some(opencode_catalog_response(
                &cwd,
                vec![json!({
                    "id": "p168-review", "name": "p168-review",
                    "description": "P168-DESC-review",
                    "path": skill_dir.join("SKILL.md"),
                    "content": "P168-BODY-review\n",
                })],
            )),
            ..Default::default()
        }],
    );
    bench.fake.rewrite(script);
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request);
    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
    let names: Vec<&str> = reply
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["p168-review"]);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_warm_empty_response_needs_no_extra_event() {
    let mut bench = Bench::with_catalog_timeout(catalog_session_only(), Duration::from_millis(500));
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let builtin = json!({
        "id": "opencode", "name": "opencode",
        "description": "builtin", "path": "skill://opencode/SKILL.md",
        "content": "builtin body",
    });
    bench.fake.set_override(
        "GET",
        "/api/skill",
        &opencode_catalog_response(&cwd, vec![builtin]),
    );
    bench.start_ok().await;
    let first_request = catalog_request(&bench);
    let mut first_handle = bench.adapter.request_session_catalog(first_request);
    let first = live_catalog_reply(&mut bench, &mut first_handle).await;
    assert_eq!(first.status, SessionCatalogStatus::Ready as i32);
    assert!(first.entries.is_empty());

    bench.fake.set_override(
        "GET",
        "/api/skill",
        &opencode_catalog_response(&cwd, Vec::new()),
    );
    let second_request = catalog_request(&bench);
    let mut second_handle = bench.adapter.request_session_catalog(second_request);
    let second = live_catalog_reply(&mut bench, &mut second_handle).await;
    assert_eq!(second.status, SessionCatalogStatus::Ready as i32);
    assert!(second.entries.is_empty());
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_uncorrelated_event_does_not_make_ready_empty() {
    let base = catalog_session_only();
    let mut bench = Bench::with_catalog_timeout(base, Duration::from_millis(80));
    let cwd = std::fs::canonicalize(opencode::workdir(&bench.fake)).unwrap();
    let mut script = catalog_session_only();
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: "/api/skill".into(),
        reply: Reply {
            body: Some(opencode_catalog_response(&cwd, Vec::new())),
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "skill.updated",
            "location": {"directory": "/synthetic/other"},
            "data": {},
        })],
    });
    bench.fake.rewrite(script);
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request.clone());
    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
    assert!(reply.entries.is_empty());
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_is_unavailable_on_other_verified_opencode_version() {
    let mut script = session_only();
    script.version = "opencode v2.4.1".into();
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": "2.4.1", "pid": "$PID"})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request.clone());
    let reply = handle
        .try_take()
        .expect("unverified catalog version answered");
    assert_eq!(reply.status, SessionCatalogStatus::Unavailable as i32);
    assert_eq!(reply.request.as_ref(), Some(&request));
    let requests = bench.fake.requests();
    assert!(
        requests
            .iter()
            .all(|request| !(request["method"] == "GET" && request["path"] == "/api/skill"))
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_refuses_wrong_location_and_binding() {
    let mut bench = Bench::new(catalog_session_only());
    bench.fake.set_override(
        "GET",
        "/api/skill",
        &json!({"location": {"directory": "/synthetic/other"}, "data": []}),
    );
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request.clone());
    let reply = live_catalog_reply(&mut bench, &mut handle).await;
    assert_eq!(reply.status, SessionCatalogStatus::Unavailable as i32);
    assert!(reply.entries.is_empty());

    let mutations: [fn(&mut RequestSessionCatalog); 3] = [
        |request| request.harness = "codex".into(),
        |request| request.execution_id = Uuid::now_v7().to_string(),
        |request| request.execution_generation += 1,
    ];
    for mutate in mutations {
        let mut wrong = request.clone();
        mutate(&mut wrong);
        let mut handle = bench.adapter.request_session_catalog(wrong.clone());
        let reply = handle.try_take().expect("invalid binding answered at once");
        assert_eq!(reply.status, SessionCatalogStatus::Unavailable as i32);
        assert_eq!(reply.request.as_ref(), Some(&wrong));
    }
    let requests = bench.fake.requests();
    let skill_reads = requests
        .iter()
        .filter(|request| request["method"] == "GET" && request["path"] == "/api/skill")
        .count();
    assert_eq!(skill_reads, 1, "invalid bindings must not reach the server");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_catalog_is_unavailable_in_read_only_and_revokes_pending_on_input() {
    let mut bench = Bench::new(catalog_session_only());
    bench.spec.permission_mode = "read_only".into();
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request);
    let reply = handle.try_take().expect("read_only answered at once");
    assert_eq!(reply.status, SessionCatalogStatus::Unavailable as i32);
    bench.close(CloseMode::Graceful).await;

    let mut bench = Bench::new(catalog_session_only());
    bench.start_ok().await;
    let request = catalog_request(&bench);
    let mut handle = bench.adapter.request_session_catalog(request);
    let input = bench.input("new input");
    assert!(matches!(
        bench.adapter.steer(&input).await,
        SteerOutcome::NotApplicable(_)
    ));
    let reply = handle.try_take().expect("pending catalog revoked at once");
    assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
    assert!(reply.entries.is_empty());
    bench.close(CloseMode::Graceful).await;
}

// Проба каталога тоже поднимает сервер на общей базе: с 2.4.1 она обязана нести слой.
#[tokio::test]
async fn discover_suppresses_side_effect_plugins_on_verified_versions() {
    let mut script = Script {
        version: "opencode v2.4.6".into(),
        ..Default::default()
    };
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    discover(&cfg, &data).await.unwrap();
    fake.wait_gone().await;
    let content: Value = serde_json::from_str(
        fake.boot()["env"]["OPENCODE_CONFIG_CONTENT"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        content,
        json!({"plugins": ["-opencode.fork-notice", "-opencode.goal"]})
    );
}

#[tokio::test]
async fn discover_guards_cross_session_on_2_6() {
    let mut script = Script {
        version: "opencode v2.6.0".into(),
        ..Default::default()
    };
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    discover(&cfg, &data).await.unwrap();
    fake.wait_gone().await;
    let content: Value = serde_json::from_str(
        fake.boot()["env"]["OPENCODE_CONFIG_CONTENT"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        content,
        json!({
            "plugins": [
                "-opencode.fork-notice",
                "-opencode.goal",
                "-opencode.tool.cross-session"
            ],
            "experimental": {"subagent_depth": 1}
        })
    );
}

#[tokio::test]
async fn discover_guards_cross_session_on_untested_newer() {
    let mut script = Script {
        version: "opencode v2.7.0".into(),
        ..Default::default()
    };
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    let catalog = discover(&cfg, &data).await.unwrap();
    assert_eq!(
        catalog.version,
        canterlot_worker::adapter::cli_version::CliVersion::UntestedNewer("2.7.0".into())
    );
    fake.wait_gone().await;
    let content: Value = serde_json::from_str(
        fake.boot()["env"]["OPENCODE_CONFIG_CONTENT"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        content,
        json!({
            "plugins": [
                "-opencode.fork-notice",
                "-opencode.goal",
                "-opencode.tool.cross-session"
            ],
            "experimental": {"subagent_depth": 1}
        })
    );
}

#[tokio::test]
async fn discover_reports_2_6_0_as_verified() {
    let mut script = Script {
        version: "opencode v2.6.0".into(),
        ..Default::default()
    };
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    let catalog = discover(&cfg, &data).await.unwrap();
    fake.wait_gone().await;
    assert_eq!(
        catalog.version,
        canterlot_worker::adapter::cli_version::CliVersion::Verified("2.6.0".into())
    );
}

#[tokio::test]
async fn discover_reports_2_6_1_as_verified() {
    let mut script = Script {
        version: "opencode v2.6.1".into(),
        ..Default::default()
    };
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    let catalog = discover(&cfg, &data).await.unwrap();
    fake.wait_gone().await;
    assert_eq!(
        catalog.version,
        canterlot_worker::adapter::cli_version::CliVersion::Verified("2.6.1".into())
    );
}

#[tokio::test]
async fn discover_reports_2_6_3_as_verified() {
    let mut script = Script {
        version: "opencode v2.6.3".into(),
        ..Default::default()
    };
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    let catalog = discover(&cfg, &data).await.unwrap();
    fake.wait_gone().await;
    assert_eq!(
        catalog.version,
        canterlot_worker::adapter::cli_version::CliVersion::Verified("2.6.3".into())
    );
}

// До 2.4.1 таких плагинов нет, и лишний ключ в слое не появляется.
#[tokio::test]
async fn discover_leaves_older_versions_without_the_plugin_layer() {
    let mut script = verified_cli();
    script.set_route("GET", "/api/model", vec![catalog_reply(json!([]))]);
    let fake = Fake::new(script);
    let data = fake.dir.path().join("data");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    discover(&cfg, &data).await.unwrap();
    fake.wait_gone().await;
    assert!(
        fake.boot()["env"].get("OPENCODE_CONFIG_CONTENT").is_none(),
        "{}",
        fake.boot()["env"]
    );
}

fn with_rules_route(mut script: Script, replies: Vec<Reply>) -> Script {
    let session = session_of(&script);
    script.set_route("PATCH", &format!("/api/session/{session}"), replies);
    script
}

fn mode_change(mode: &str) -> SettingsChange {
    SettingsChange {
        permission_mode: Some(mode.into()),
        ..Default::default()
    }
}

fn position(requests: &[Value], method: &str, tail: &str) -> usize {
    requests
        .iter()
        .position(|request| request["method"] == method && path_of(request).ends_with(tail))
        .unwrap_or_else(|| panic!("{method} {tail}: {requests:?}"))
}

// Смена режима на ходу: новые правила раньше ввода, режим отметок меняется вместе с ними.

// `null` сервер игнорирует: снять правила можно только пустым списком.

fn prompt_texts(requests: &[Value]) -> Vec<String> {
    requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/prompt"))
        .map(|request| request["body"]["text"].as_str().unwrap().to_owned())
        .collect()
}

// Сервер при выходе из `read_only` сам присылает модели `<system-update>` с Code Mode, и она
// перестаёт звать `shell` напрямую: первый ввод после выхода несёт напоминание, один раз.
#[tokio::test]
async fn leaving_read_only_adds_a_note_to_the_first_input_only() {
    let mut bench = Bench::new(with_rules_route(two_turns(), vec![reply_204()]));
    bench.spec.permission_mode = "read_only".into();
    bench.start_ok().await;
    let mut first = bench.input("раз");
    first.settings = Some(mode_change("bypass"));
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;
    let second = bench.input("два");
    bench.accepted(&second).await;
    let texts = prompt_texts(&bench.fake.requests());
    assert!(texts[0].ends_with("\n\nраз"), "{}", texts[0]);
    assert!(texts[0].contains("`shell`") && texts[0].contains("`question`"));
    assert!(texts[0].starts_with("<system-reminder>"), "{}", texts[0]);
    assert_eq!(texts[1], "два");
    bench.close(CloseMode::Graceful).await;
}

// Хаб нового режима не принял: выход из `read_only` не состоялся, напоминание ждёт повтора.
#[tokio::test]
async fn refused_input_keeps_the_note_owed_to_the_next_one() {
    let mut script = with_rules_route(ready(), vec![reply_204(), reply_204(), reply_204()]);
    set_prompt_reply(&mut script, |reply| {
        *reply = Reply {
            status: 400,
            body: Some(json!({"_tag": "InvalidRequestError"})),
            ..Default::default()
        };
    });
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "read_only".into();
    bench.start_ok().await;
    let mut input = bench.input("раз");
    input.settings = Some(mode_change("bypass"));
    assert!(matches!(
        bench.transmit(&input).await,
        TransmitOutcome::Rejected(_)
    ));
    let mut again = bench.input("раз");
    again.settings = Some(mode_change("bypass"));
    let _ = bench.transmit(&again).await;
    let texts = prompt_texts(&bench.fake.requests());
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts.iter().all(|text| text.contains("`shell`")),
        "{texts:?}"
    );
    bench.close(CloseMode::Graceful).await;
}

// Потомок получает копию правил при создании: `read_only` родителя его не трогает сам.
#[tokio::test]
async fn mode_change_reaches_the_live_children() {
    let capture = two_turns();
    let session = session_of(&capture);
    let child = "ses_child00000000000000000000000".to_owned();
    let mut script = with_rules_route(capture, vec![reply_204()]);
    script.set_route("PATCH", &format!("/api/session/{child}"), vec![reply_204()]);
    let created = script
        .steps
        .iter()
        .position(|step| matches!(step, Step::Emit { .. }))
        .unwrap();
    script.steps.insert(
        created,
        Step::Emit {
            events: vec![json!({"type": "session.created",
                "data": {"sessionID": child, "parentID": session}})],
        },
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let first = bench.input("раз");
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;
    let mut second = bench.input("два");
    second.settings = Some(mode_change("read_only"));
    bench.accepted(&second).await;
    let requests = bench.fake.requests();
    let patched: Vec<&str> = requests
        .iter()
        .filter(|request| request["method"] == "PATCH")
        .map(path_of)
        .collect();
    assert_eq!(patched.len(), 2, "{requests:?}");
    assert!(patched.iter().any(|path| path.ends_with(&child)));
    bench.close(CloseMode::Graceful).await;
}

// Правила не применились: ввод не уходит, а следующий ввод применяет их снова.

// Отказ в приёме ввода оставляет прежний режим: хаб нового не применил.

// Период без ввода может начаться раньше следующего ввода: `bypass`, который хаб не принял,
// не должен дождаться его на сервере.

#[tokio::test]
async fn a_locked_turn_resumes_and_finishes_without_an_error_block() {
    let mut script = ready();
    script_with_locked_runs(&mut script, 1);
    let mut bench = Bench::new(script);
    bench
        .adapter
        .set_db_lock_delays(vec![Duration::from_millis(20), Duration::from_millis(40)]);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(
        text_of(&events, "Error").is_empty(),
        "a transient lock must not become an error block"
    );
    let notices = text_of(&events, "Warning");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("база занята"), "{}", notices[0]);
    let prompts: Vec<_> = bench
        .fake
        .requests()
        .into_iter()
        .filter(|request| path_of(request).ends_with("/prompt"))
        .collect();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert_eq!(prompts[1]["body"]["text"], json!("continue"));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn a_locked_turn_is_retried_no_more_than_twice() {
    let mut script = ready();
    script_with_locked_runs(&mut script, 3);
    let mut bench = Bench::new(script);
    bench
        .adapter
        .set_db_lock_delays(vec![Duration::from_millis(20), Duration::from_millis(40)]);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let errors = text_of(&events, "Error");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("Failed to execute statement"));
    let prompts = bench
        .fake
        .requests()
        .into_iter()
        .filter(|request| path_of(request).ends_with("/prompt"))
        .count();
    assert_eq!(prompts, 3, "first prompt and two resumes");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn a_locked_session_create_is_retried_until_the_server_answers() {
    let mut script = ready();
    let locked = Reply {
        status: 500,
        body: Some(json!({"_tag": "UnknownError", "message": "Failed to execute statement"})),
        ..Default::default()
    };
    let position = script
        .steps
        .iter()
        .position(|step| {
            matches!(step, Step::Expect { method, path, .. }
                if method == "POST" && path == "/api/session")
        })
        .unwrap();
    for _ in 0..2 {
        script.steps.insert(
            position,
            Step::Expect {
                method: "POST".into(),
                path: "/api/session".into(),
                reply: locked.clone(),
                bind: Default::default(),
            },
        );
    }
    let mut bench = Bench::new(script);
    bench
        .adapter
        .set_db_lock_delays(vec![Duration::from_millis(20), Duration::from_millis(40)]);
    bench.start_ok().await;
    let creates = bench
        .fake
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "POST" && path_of(request) == "/api/session")
        .count();
    assert_eq!(creates, 3, "two refusals and the real create");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn a_locked_session_create_stops_after_three_attempts() {
    let mut script = ready();
    let locked = Reply {
        status: 500,
        body: Some(json!({"_tag": "UnknownError", "message": "Failed to execute statement"})),
        ..Default::default()
    };
    let position = script
        .steps
        .iter()
        .position(|step| {
            matches!(step, Step::Expect { method, path, .. }
                if method == "POST" && path == "/api/session")
        })
        .unwrap();
    for _ in 0..3 {
        script.steps.insert(
            position,
            Step::Expect {
                method: "POST".into(),
                path: "/api/session".into(),
                reply: locked.clone(),
                bind: Default::default(),
            },
        );
    }
    let mut bench = Bench::new(script);
    bench
        .adapter
        .set_db_lock_delays(vec![Duration::from_millis(20), Duration::from_millis(40)]);
    assert_eq!(bench.fail_reason().await, "session_create_failed");
    let creates = bench
        .fake
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "POST" && path_of(request) == "/api/session")
        .count();
    assert_eq!(creates, 3);
}

/// Переписывает первый ход: `runs - 1` падений на замке базы, между ними `continue`,
/// и успешный конец. Хвост последнего отказа ошибкой становится только после всех повторов.
fn script_with_locked_runs(script: &mut Script, runs: usize) {
    let (started, succeeded) = script
        .steps
        .iter()
        .find_map(|step| {
            let Step::Emit { events } = step else {
                return None;
            };
            let started = events
                .iter()
                .find(|event| event["type"] == "session.execution.started")?
                .clone();
            let succeeded = events
                .iter()
                .find(|event| event["type"] == "session.execution.succeeded")?
                .clone();
            Some((started, succeeded))
        })
        .expect("recorded started and succeeded");
    let mut failed = succeeded.clone();
    failed["type"] = json!("session.execution.failed");
    failed["data"]["error"] = json!({"type": "unknown", "message": "Failed to execute statement"});
    let position = script
        .steps
        .iter()
        .position(|step| {
            let Step::Emit { events } = step else {
                return false;
            };
            events
                .iter()
                .any(|event| event["type"] == "session.execution.succeeded")
        })
        .unwrap();
    let Step::Emit { events } = &mut script.steps[position] else {
        unreachable!();
    };
    for event in events {
        if event["type"] == "session.execution.succeeded" {
            *event = failed.clone();
        }
    }
    let session = started["data"]["sessionID"].as_str().unwrap().to_owned();
    let mut insert_at = position + 1;
    for _ in 1..runs {
        script
            .steps
            .insert(insert_at, locked_prompt_expect(&session, "msg_retry"));
        script.steps.insert(
            insert_at + 1,
            Step::Emit {
                events: vec![started.clone(), failed.clone()],
            },
        );
        insert_at += 2;
    }
    script
        .steps
        .insert(insert_at, locked_prompt_expect(&session, "msg_done"));
    script.steps.insert(
        insert_at + 1,
        Step::Emit {
            events: vec![started, succeeded],
        },
    );
}

fn locked_prompt_expect(session: &str, id: &str) -> Step {
    Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{session}/prompt"),
        reply: Reply {
            status: 200,
            body: Some(json!({"data": {"id": id}})),
            ..Default::default()
        },
        bind: [(id.to_owned(), "/id".to_owned())].into_iter().collect(),
    }
}

#[tokio::test]
async fn failed_run_shows_an_error_block_and_still_finishes() {
    let mut script = ready();
    for step in &mut script.steps {
        let Step::Emit { events } = step else {
            continue;
        };
        for event in events {
            if event["type"] == "session.execution.succeeded" {
                event["type"] = "session.execution.failed".into();
                event["data"]["error"] =
                    json!({"type": "provider.internal", "message": "упал провайдер"});
            }
        }
    }
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let errors = text_of(&events, "Error");
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("упал провайдер"));
    assert!(errors[0].contains("provider.internal"));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockStarted { kind: BlockKind::Error, input_command_id, .. }
            if *input_command_id == Some(input.command_id)
    )));
    let prompts = bench
        .fake
        .requests()
        .into_iter()
        .filter(|request| path_of(request).ends_with("/prompt"))
        .count();
    assert_eq!(prompts, 1, "only the lock failure is retried");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn unknown_event_does_not_stop_the_turn() {
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .rposition(|step| matches!(step, Step::Emit { .. }))
        .unwrap();
    script.steps.insert(
        position,
        Step::Emit {
            events: vec![
                json!({"type": "session.brand.new", "data": {"sessionID": "ses_x"}}),
                json!({"type": "brand.new", "data": {}}),
            ],
        },
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("say hello");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic { kind: "unknown_event", required: false, event_type, .. }
            if event_type == "brand.new"
    )));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn garbled_terminal_frame_stops_the_execution() {
    let mut script = ready();
    script.steps.push(Step::Frame {
        raw: "data: {\"type\":\"session.execution.succ\n\n".into(),
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("say hello");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    loop {
        match bench.event().await {
            AdapterEvent::Diagnostic { kind, required, .. } => {
                assert_eq!(kind, "unparsed_event");
                assert!(required);
                break;
            }
            AdapterEvent::Phase { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn lost_stream_stops_the_server_instead_of_waiting_forever() {
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    script.steps.truncate(position + 1);
    script.steps.push(Step::Stall { ms: 100 });
    script.refuse_events_from = Some(2);
    script.steps.push(Step::DropSse);
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let mut lost = false;
    loop {
        match bench.event().await {
            AdapterEvent::Diagnostic {
                kind: "event_stream_lost",
                ..
            } => lost = true,
            // Закрытый stdin и SIGTERM идут подряд, сервер выходит по первому из них.
            AdapterEvent::ProcessExited { code, .. } => {
                assert!(matches!(code, Some(0 | 130)), "{code:?}");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(lost);
    assert!(matches!(
        bench.transmit(&bench.input("y")).await,
        TransmitOutcome::Undetermined
    ));
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn lost_stream_escalates_when_the_server_ignores_the_signal() {
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    script.steps.truncate(position + 1);
    script.steps.push(Step::Stall { ms: 100 });
    script.refuse_events_from = Some(2);
    script.steps.push(Step::DropSse);
    script.ignore_eof = true;
    script.ignore_term = true;
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    loop {
        if let AdapterEvent::ProcessExited { signal, .. } = bench.event().await {
            assert_eq!(signal, Some(9));
            break;
        }
    }
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;
}

#[tokio::test]
async fn server_death_during_a_turn_keeps_the_last_events() {
    let mut script = ready();
    script.steps.push(Step::Stall { ms: 100 });
    script.steps.push(Step::Die {
        code: 3,
        kill: true,
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("say hello");
    bench.accepted(&input).await;
    let mut finished = false;
    loop {
        match bench.event().await {
            AdapterEvent::RunFinished { .. } => finished = true,
            AdapterEvent::ProcessExited { signal, .. } => {
                assert_eq!(signal, Some(9));
                break;
            }
            _ => {}
        }
    }
    assert!(
        finished,
        "the stream tail reaches the journal before the exit"
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn next_event_is_cancel_safe() {
    let mut bench = Bench::new(ready());
    bench.start_ok().await;
    let input = bench.input("say hello");
    bench.accepted(&input).await;
    let mut events = Vec::new();
    while !events
        .iter()
        .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
    {
        if let Ok(event) =
            tokio::time::timeout(Duration::from_millis(1), bench.adapter.next_event()).await
        {
            events.push(event);
        }
    }
    assert_eq!(text_of(&events, "Text"), ["Hello world"]);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn debug_of_events_hides_the_conversation() {
    let mut bench = Bench::new(ready());
    bench.start_ok().await;
    let input = bench.input("say hello");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let shown = format!("{events:?}");
    assert!(!shown.contains("Hello"), "{shown}");
    assert!(!shown.contains("think more"), "{shown}");
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn bypass_shows_tools_without_a_mark() {
    let mut bench = Bench::new(tools());
    bench.start_ok().await;
    let input = bench.input("run tools");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let calls = calls(&events);
    assert_eq!(calls.len(), 7);
    assert!(calls.iter().all(|call| call.approved_by.is_none()));
    assert_eq!(text_of(&events, "ToolResult").len(), 7);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn owner_mode_marks_tool_results_that_ran_without_a_prompt() {
    let mut bench = Bench::new(tools());
    bench.spec.permission_mode = "owner".into();
    bench.start_ok().await;
    let input = bench.input("run tools");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    // Начало вызова уходит по готовности входа без пометки: время честное.
    let calls = calls(&events);
    assert_eq!(calls.len(), 7);
    assert!(
        calls
            .iter()
            .all(|call| call.approved_by.is_none() && !call.tool.is_empty())
    );
    // Запрос так и не пришёл: пометка политики на результатах.
    let marks = result_marks(&events);
    assert_eq!(marks.len(), 7);
    for mark in &marks {
        assert_eq!(mark.as_deref(), Some("cli_policy"));
    }
    bench.close(CloseMode::Graceful).await;
}

// Запрос разрешения снимает удержание без пометки: решал не CLI.

// Режим `ask`: запрос доходит карточкой, ход ждёт решения владельца.
// Режим `ask`: запрос доходит карточкой, ход ждёт решения владельца.
/// Запросы разрешений на общем стенде: ходы идут подряд, у каждого свой id запроса,
/// иначе сервер склеил бы решения. События хода берутся из записи как есть, только
/// id сессии приводится к стенду. Полный хвост нужен проверкам блоков и фаз.
fn permission_script(cases: Vec<(Reply, bool)>) -> Script {
    let template = permission_turn();
    let capture_session = session_of(&template);
    let ready_session = session_of(&ready());
    let message_rec = template
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Expect {
                method,
                path,
                reply,
                ..
            } if method == "POST" && path.ends_with("/prompt") => reply
                .body
                .as_ref()
                .and_then(|body| body.pointer("/data/id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .unwrap();
    let call_rec = template
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Emit { events } => Some(events.clone()),
            _ => None,
        })
        .flatten()
        .find(|event| event["type"] == "session.tool.called")
        .and_then(|event| event["data"]["id"].as_str().map(str::to_owned))
        .unwrap();
    let relocate = |value: &Value, message: &str, call: &str| {
        let text = serde_json::to_string(value).unwrap();
        let text = text.replace(&capture_session, &ready_session);
        let text = text.replace(&message_rec, message);
        let text = text.replace(&call_rec, call);
        serde_json::from_str(&text).unwrap()
    };
    let emits: Vec<Vec<Value>> = template
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Emit { events } => Some(events.clone()),
            _ => None,
        })
        .collect();
    let flat: Vec<Value> = emits.into_iter().flatten().collect();
    let asked_at = flat
        .iter()
        .position(|event| event["type"] == "permission.asked")
        .unwrap();
    let replied_at = flat
        .iter()
        .position(|event| event["type"] == "permission.replied")
        .unwrap();
    let asked = flat[asked_at].clone();
    let prefix = flat[..asked_at].to_vec();
    let replied = flat[replied_at].clone();
    let rest = flat[replied_at + 1..].to_vec();
    let prompt = format!("/api/session/{ready_session}/prompt");
    let mut script = session_only();
    for (n, (reply, full_tail)) in cases.into_iter().enumerate() {
        let request = format!("per_clone{n:03}");
        let recorded = format!("msg_clone{n:03}");
        let call = format!("call_clone{n:03}");
        let relocate = |value: &Value| relocate(value, &recorded, &call);
        script.steps.push(Step::Expect {
            method: "POST".into(),
            path: prompt.clone(),
            reply: Reply {
                body: Some(json!({"data": {"id": recorded}})),
                ..Default::default()
            },
            bind: [(recorded.clone(), "/id".to_owned())].into_iter().collect(),
        });
        // Ввод виден очереди раньше начала шага, иначе ход сочтут чужим.
        let mut turn: Vec<Value> = vec![
            relocate(&json!({"type": "session.inbox.enqueued",
                "data": {"inboxID": recorded, "sessionID": ready_session}})),
            relocate(&json!({"type": "session.inbox.delivered",
                "data": {"inboxID": recorded, "sessionID": ready_session}})),
        ];
        turn.extend(prefix.iter().map(relocate));
        let mut asked = relocate(&asked);
        asked["data"]["id"] = request.clone().into();
        turn.push(asked);
        script.steps.push(Step::Emit { events: turn });
        script.steps.push(Step::Expect {
            method: "POST".into(),
            path: format!("/api/session/{ready_session}/permission/{request}/reply"),
            reply,
            bind: Default::default(),
        });
        let mut end = Vec::new();
        let mut replied = relocate(&replied);
        replied["data"]["requestID"] = request.clone().into();
        end.push(replied);
        if full_tail {
            end.extend(rest.iter().map(relocate));
        } else {
            end.push(finish(&ready_session));
        }
        script.steps.push(Step::Emit { events: end });
    }
    script
}

// Решения по запросам на общем стенде: карточки открываются по очереди, ответ
// каждого случая уходит ровно один раз.
#[tokio::test]
async fn permission_decisions_reach_the_server_once() {
    let ok = || Reply {
        status: 204,
        ..Default::default()
    };
    let mut bench = Bench::new(permission_script(vec![
        (ok(), true),  // карточка с полями запроса
        (ok(), true),  // запрос с промптом без пометки
        (ok(), false), // отказ без сообщения
        (ok(), false), // отказ с пробелами
        (ok(), false), // отказ с текстом
        (ok(), false), // повтор решения
        (
            Reply {
                status: 404,
                body: Some(json!({"_tag": "PermissionNotFoundError", "message": "gone"})),
                ..Default::default()
            },
            false,
        ),
        (
            Reply {
                status: 500,
                body: Some(json!({"_tag": "InternalError"})),
                ..Default::default()
            },
            false,
        ),
        (
            Reply {
                status: 503,
                body: Some(json!({"_tag": "InternalError"})),
                ..Default::default()
            },
            false,
        ),
        (ok(), false), // отказ мимо владельца
    ]));
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;

    // Запрос доходит карточкой, ход ждёт решения владельца.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, payload, _) = bench.until_request().await;
    assert!(request.starts_with("per_"), "{request}");
    assert_eq!(payload["tool_name"], "shell");
    assert_eq!(payload["command"], "echo one > one.txt");
    assert_eq!(payload["agent"], "orchestrator");
    assert_eq!(payload["deny_also_interrupts"], false);
    assert!(
        payload["tool_use_id"]
            .as_str()
            .unwrap()
            .starts_with("call_")
    );
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingPermission,
            ..
        }
    ));
    assert!(bench.replies().is_empty(), "no answer before the owner");
    assert!(matches!(
        bench.deliver(&request, &allow()).await,
        DecisionOutcome::Applied(_)
    ));
    assert_eq!(bench.replies()[0]["body"], json!({"decision": "once"}));
    let events = bench.until_finished(input.command_id).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::Phase {
                phase: Phase::RunningTool,
                ..
            }
        )),
        "the card is gone: {events:?}"
    );

    // Запрос разрешения снимает удержание без пометки: решал не CLI.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, _, mut events) = bench.until_request().await;
    assert!(matches!(
        bench.deliver(&request, &allow()).await,
        DecisionOutcome::Applied(_)
    ));
    events.extend(bench.until_finished(input.command_id).await);
    let calls = calls(&events);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].approved_by, None);

    // Отказ без сообщения кончает ход, поэтому сообщение есть всегда.
    for (given, sent) in [
        (None, None),
        (Some("  "), None),
        (Some("Не трогай этот файл"), Some("Не трогай этот файл")),
    ] {
        let mark = bench.fake.requests().len();
        let input = bench.input("x");
        bench.accepted(&input).await;
        let (request, ..) = bench.until_request().await;
        assert!(matches!(
            bench.deliver(&request, &deny(given)).await,
            DecisionOutcome::Applied(_)
        ));
        bench.until_finished(input.command_id).await;
        let reply = bench
            .since(mark)
            .into_iter()
            .find(|r| path_of(r).ends_with("/reply"))
            .unwrap();
        assert_eq!(reply["body"]["decision"], "reject");
        let message = reply["body"]["message"].as_str().unwrap();
        assert!(!message.trim().is_empty());
        if let Some(sent) = sent {
            assert_eq!(message, sent);
        }
    }

    // Повтор решения доходит до сервера один раз: запрос живёт только в его памяти.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    assert!(matches!(
        bench.deliver(&request, &allow()).await,
        DecisionOutcome::Applied(_)
    ));
    let DecisionOutcome::NotApplied(reason) = bench.deliver(&request, &allow()).await else {
        panic!("second decision");
    };
    assert_eq!(reason, "request_not_pending");
    bench.until_finished(input.command_id).await;
    assert_eq!(
        bench
            .since(mark)
            .into_iter()
            .filter(|r| path_of(r).ends_with("/reply"))
            .count(),
        1
    );

    // Решение по закрытому запросу не применяется.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    let DecisionOutcome::NotApplied(reason) = bench.deliver(&request, &allow()).await else {
        panic!("404 is a proven miss");
    };
    assert_eq!(reason, "request_not_pending");
    bench.until_finished(input.command_id).await;

    // Потерянные ответы не пересылаются: исход неизвестен оба раза.
    for status in [500, 503] {
        let _ = status;
        let mark = bench.fake.requests().len();
        let input = bench.input("x");
        bench.accepted(&input).await;
        let (request, ..) = bench.until_request().await;
        assert!(matches!(
            bench.deliver(&request, &allow()).await,
            DecisionOutcome::Undetermined
        ));
        assert!(matches!(
            bench.deliver(&request, &allow()).await,
            DecisionOutcome::NotApplied(_)
        ));
        bench.adapter.refuse_request(&request, "turn ended").await;
        bench.until_finished(input.command_id).await;
        assert_eq!(
            bench
                .since(mark)
                .into_iter()
                .filter(|r| path_of(r).ends_with("/reply"))
                .count(),
            1
        );
    }

    // Карточка не показана: сервер получает отказ с текстом, ход идёт дальше.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    bench
        .adapter
        .refuse_request(&request, "Request is too large to show to the owner")
        .await;
    bench.until_finished(input.command_id).await;
    let replies: Vec<_> = bench
        .since(mark)
        .into_iter()
        .filter(|r| path_of(r).ends_with("/reply"))
        .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["body"]["decision"], "reject");
    assert_eq!(
        replies[0]["body"]["message"],
        "Request is too large to show to the owner"
    );
    bench.close(CloseMode::Graceful).await;
}

// Отказ без сообщения кончает ход, поэтому сообщение есть всегда.

// Повтор решения доходит до сервера один раз: запрос живёт только в его памяти.

// Доставку не доказать: исход неизвестен, повторной отправки нет.

// Запрос живёт в памяти сервера: новый адаптер на той же сессии его не знает.
#[tokio::test]
async fn request_of_a_previous_process_is_never_answered() {
    let (script, id) = resume_script(true);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(id);
    bench.start_ok().await;
    let DecisionOutcome::NotApplied(reason) = bench
        .deliver("per_18f9febb6001B7zsfPCgwOzqXy", &allow())
        .await
    else {
        panic!("unknown request");
    };
    assert_eq!(reason, "request_not_pending");
    assert!(bench.replies().is_empty());
    bench.close(CloseMode::Graceful).await;
}

/// Записанная пачка из трёх запросов одного шага; отказ снимает всю пачку.
fn sibling_requests() -> Script {
    let capture = Script::from_capture("permissions", None);
    // Пачка записана во второй сессии прогона, сценарий ведёт её в первой.
    let session = session_of(&capture);
    let own = |mut event: Value| {
        event["data"]["sessionID"] = session.clone().into();
        event
    };
    let batch: Vec<Value> = tool_events(&capture, &["permission.asked"])
        .into_iter()
        .filter(|event| event["data"]["action"] != "shell")
        .map(own)
        .collect();
    assert_eq!(batch.len(), 3);
    let first = batch[0]["data"]["id"].as_str().unwrap().to_owned();
    let replied: Vec<Value> = tool_events(&capture, &["permission.replied"])
        .into_iter()
        .filter(|event| {
            batch
                .iter()
                .any(|asked| asked["data"]["id"] == event["data"]["requestID"])
        })
        .map(own)
        .collect();
    assert_eq!(replied.len(), 3);
    let mut script = capture
        .clone()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit { events: batch },
            Step::Expect {
                method: "POST".into(),
                path: format!("/api/session/{session}/permission/{first}/reply"),
                reply: reply_204(),
                bind: Default::default(),
            },
            Step::Emit { events: replied },
            Step::Emit {
                events: vec![finish(&session)],
            },
        ],
    );
    script
}

#[tokio::test]
async fn deny_closes_the_siblings_from_the_replied_events() {
    let mut bench = Bench::new(sibling_requests());
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (first, payload, _) = bench.until_request().await;
    assert_eq!(payload["tool_name"], "read");
    assert_eq!(payload["input"]["file_path"], "one.txt");
    let (second, payload, _) = bench.until_request().await;
    assert_eq!(payload["tool_name"], "edit");
    assert_eq!(payload["changes"][0]["path"], "w.txt");
    assert_eq!(payload["changes"][0]["kind"], "add");
    assert!(
        payload["changes"][0]["diff"]
            .as_str()
            .unwrap()
            .contains("+w")
    );
    let (third, payload, _) = bench.until_request().await;
    assert_eq!(payload["tool_name"], "external_directory");
    assert_eq!(payload["grant_root"], "/etc/*");
    assert!(matches!(
        bench.deliver(&first, &deny(Some("нельзя"))).await,
        DecisionOutcome::Applied(_)
    ));
    let events = bench.until_finished(input.command_id).await;
    let mut closed: Vec<(String, String)> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::RequestClosed { request_id, reason } => {
                Some((request_id.clone(), reason.clone()))
            }
            _ => None,
        })
        .collect();
    closed.sort();
    let mut wanted = vec![
        (second, "cli_cancelled".to_owned()),
        (third, "cli_cancelled".to_owned()),
    ];
    wanted.sort();
    assert_eq!(closed, wanted);
    bench.close(CloseMode::Graceful).await;
}

// Карточка не показана или уже закрыта: сервер получает отказ с текстом, ход идёт дальше.

// Вне хода карточку показать некому: отказ сразу, иначе вызов ждал бы вечно.
#[tokio::test]
async fn request_outside_a_turn_is_refused_at_once() {
    let capture = Script::from_capture("permissions", None);
    let asked = tool_events(&capture, &["permission.asked"]).remove(0);
    let session = asked["data"]["sessionID"].as_str().unwrap().to_owned();
    let id = asked["data"]["id"].as_str().unwrap().to_owned();
    let mut script = capture
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let create = script
        .steps
        .iter()
        .position(|step| step.expected_path().is_some())
        .unwrap();
    script.steps.truncate(create + 1);
    script.steps.push(Step::Stall { ms: 400 });
    script.steps.push(Step::Emit {
        events: vec![asked],
    });
    script.set_route(
        "POST",
        &format!("/api/session/{session}/permission/{id}/reply"),
        vec![reply_204()],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let diagnostic = bench.event().await;
    assert!(
        matches!(
            diagnostic,
            AdapterEvent::Diagnostic {
                kind: "request_outside_turn",
                required: false,
                ..
            }
        ),
        "{diagnostic:?}"
    );
    tokio::time::timeout(WAIT, async {
        while bench.replies().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("refusal");
    let reply = bench.replies().remove(0);
    assert_eq!(reply["body"]["decision"], "reject");
    assert!(
        reply["body"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty())
    );
    bench.close(CloseMode::Graceful).await;
}

// Прерывание снимает запрос без `permission.replied`, виден только конец инструмента.
#[tokio::test]
async fn aborted_tool_closes_its_request() {
    let capture = Script::from_capture("permissions", None);
    let session = session_of(&capture);
    let mut prefix = tool_prefix(&capture);
    let asked = tool_events(&capture, &["permission.asked"]).remove(0);
    let called = prefix.last().unwrap().clone();
    prefix.push(asked.clone());
    let failed = json!({"type": "session.tool.failed", "data": {
        "sessionID": session,
        "assistantMessageID": called["data"]["assistantMessageID"],
        "id": called["data"]["id"],
        "error": {"type": "aborted", "message": "Tool execution interrupted"},
        "executed": false,
    }});
    let mut script = capture
        .clone()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit { events: prefix },
            Step::Stall { ms: 200 },
            Step::Emit {
                events: vec![
                    failed,
                    json!({"type": "session.execution.interrupted",
                        "data": {"sessionID": session, "reason": "user"}}),
                ],
            },
        ],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    let events = bench.until_finished(input.command_id).await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RequestClosed { request_id, reason }
            if *request_id == request && reason == "cli_cancelled"
    )));
    refusals_settle().await;
    assert!(bench.replies().is_empty(), "{:?}", bench.replies());
    bench.close(CloseMode::Graceful).await;
}

// Команда пошла без запроса: вызов виден сразу без пометки; пометка политики
// встанет на результат, когда станет ясно, что запроса не будет.
#[tokio::test]
async fn tool_call_without_a_prompt_is_visible_immediately() {
    let capture = Script::from_capture("tools", None);
    let session = session_of(&capture);
    let prefix = tool_prefix(&capture);
    let progress = tool_events(&capture, &["session.tool.progress"]);
    let mut script = tools();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit { events: prefix },
            Step::Emit {
                events: progress[..1].to_vec(),
            },
            Step::Stall { ms: 3000 },
            Step::Emit {
                events: vec![finish(&session)],
            },
        ],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "owner".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let started = std::time::Instant::now();
    loop {
        if let AdapterEvent::BlockStarted {
            kind: BlockKind::ToolCall,
            approved_by,
            ..
        } = bench.event().await
        {
            assert_eq!(approved_by, None);
            break;
        }
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    bench.close(CloseMode::Force).await;
}

// Ход кончился без конца вызова: вызов уже виден без пометки, результат не придёт.
#[tokio::test]
async fn end_of_a_turn_keeps_the_call_without_a_mark() {
    let capture = Script::from_capture("tools", None);
    let session = session_of(&capture);
    let prefix = tool_prefix(&capture);
    let mut script = tools();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit { events: prefix },
            Step::Emit {
                events: vec![finish(&session)],
            },
        ],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "owner".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let calls = calls(&events);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].approved_by, None);
    bench.close(CloseMode::Graceful).await;
}

// Без ответа ход висел бы вечно: форма снимается с сообщением, ход продолжается.
/// Первый ход записи вопросов: два вопроса, ответ, конец хода.
fn question_turn() -> Script {
    Script::from_capture("question", None)
        .first_run()
        .without_replies(409)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

fn answers(items: &[(&str, AnswerValue)]) -> DecisionPayload {
    DecisionPayload::Question {
        answers: items
            .iter()
            .map(|(id, value)| ((*id).to_owned(), value.clone()))
            .collect(),
    }
}

fn single(text: &str) -> AnswerValue {
    AnswerValue::Single(text.into())
}

fn multiple(values: &[&str]) -> AnswerValue {
    AnswerValue::Multiple(values.iter().map(|value| (*value).to_owned()).collect())
}
/// Вопросы формы на общем стенде: у каждого случая свой id формы. Конец хода общий,
/// отмена уходит маршрутом с id случая.
fn question_script(cases: Vec<QuestionCase>) -> Script {
    let template = question_turn();
    let capture_session = session_of(&template);
    let ready_session = session_of(&ready());
    let asked_template: Value = template
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Emit { events } => Some(events.clone()),
            _ => None,
        })
        .flatten()
        .find(|event| event["type"] == "form.created")
        .unwrap();
    let form_rec = asked_template["data"]["form"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let message_rec = template
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Expect {
                method,
                path,
                reply,
                ..
            } if method == "POST" && path.ends_with("/prompt") => reply
                .body
                .as_ref()
                .and_then(|body| body.pointer("/data/id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .next()
        .unwrap();
    let prefix: Vec<Value> = {
        let flat: Vec<Value> = template
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Emit { events } => Some(events.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let at = flat
            .iter()
            .position(|event| event["type"] == "form.created")
            .unwrap();
        flat[..at].to_vec()
    };
    let prompt = format!("/api/session/{ready_session}/prompt");
    let mut script = session_only();
    for (n, case) in cases.into_iter().enumerate() {
        let request = format!("frm_clone{n:03}");
        let recorded = format!("msg_clone{n:03}");
        let rewrite = |value: &Value| {
            let mut text = serde_json::to_string(value).unwrap();
            text = text.replace(&capture_session, &ready_session);
            text = text.replace(&form_rec, &request);
            text = text.replace(&message_rec, &recorded);
            serde_json::from_str(&text).unwrap()
        };
        script.steps.push(Step::Expect {
            method: "POST".into(),
            path: prompt.clone(),
            reply: Reply {
                body: Some(json!({"data": {"id": recorded}})),
                ..Default::default()
            },
            bind: [(recorded.clone(), "/id".to_owned())].into_iter().collect(),
        });
        let mut asked: Value = rewrite(&asked_template);
        asked["data"]["id"] = request.clone().into();
        asked["data"]["form"]["id"] = request.clone().into();
        if let Some(edit) = case.edit_asked {
            edit(&mut asked["data"]["form"]);
        }
        let owner = asked["data"]["form"]["sessionID"]
            .as_str()
            .unwrap_or(&ready_session)
            .to_owned();
        let mut turn = vec![
            rewrite(&json!({"type": "session.inbox.enqueued",
                "data": {"inboxID": recorded, "sessionID": ready_session}})),
            rewrite(&json!({"type": "session.inbox.delivered",
                "data": {"inboxID": recorded, "sessionID": ready_session}})),
            rewrite(&json!({"type": "session.execution.started",
                "data": {"sessionID": ready_session}})),
        ];
        turn.extend(prefix.iter().map(rewrite));
        turn.push(asked);
        script.steps.push(Step::Emit { events: turn });
        case.append(
            &mut script,
            &ready_session,
            &owner,
            &request,
            &recorded,
            rewrite,
        );
    }
    script
}

enum QuestionEnd {
    Answered(Reply),
    Cancelled,
    ServerCancelled,
    Invalid(Reply),
}

struct QuestionCase {
    edit_asked: Option<fn(&mut Value)>,
    end: QuestionEnd,
}

impl QuestionCase {
    fn append(
        self,
        script: &mut Script,
        session: &str,
        owner: &str,
        request: &str,
        recorded: &str,
        rewrite: impl Fn(&Value) -> Value,
    ) {
        let answer_path = format!("/api/session/{session}/form/{request}/reply");
        match self.end {
            QuestionEnd::Answered(reply) => {
                script.steps.push(Step::Expect {
                    method: "POST".into(),
                    path: answer_path,
                    reply,
                    bind: Default::default(),
                });
                script.steps.push(Step::Emit {
                    events: vec![
                        rewrite(&json!({"type": "form.replied",
                            "data": {"id": request, "sessionID": session}})),
                        finish(session),
                    ],
                });
            }
            QuestionEnd::Cancelled => {
                script.steps.push(Step::Stall { ms: 200 });
                script.steps.push(Step::Emit {
                    events: vec![finish(session)],
                });
                script.set_route(
                    "DELETE",
                    &format!("/api/session/{owner}/form/{request}"),
                    vec![reply_204()],
                );
            }
            QuestionEnd::ServerCancelled => {
                script.steps.push(Step::Emit {
                    events: vec![
                        rewrite(&json!({"type": "form.cancelled",
                            "data": {"id": request, "sessionID": session}})),
                        finish(session),
                    ],
                });
            }
            QuestionEnd::Invalid(reply) => {
                script.steps.push(Step::Expect {
                    method: "POST".into(),
                    path: answer_path,
                    reply,
                    bind: Default::default(),
                });
                script.set_route(
                    "DELETE",
                    &format!("/api/session/{owner}/form/{request}"),
                    vec![reply_204()],
                );
                script.steps.push(Step::Emit {
                    events: vec![finish(session)],
                });
            }
        }
        let _ = recorded;
    }
}

// Вопрос доходит карточкой, а ответ идёт по ключам формы.
// Вопросы формы на общем стенде: карточки открываются по очереди, ответ каждого
// случая уходит один раз, отмены идут маршрутом с id случая.
#[tokio::test]
async fn question_answers_go_by_the_form_keys() {
    fn echo(answer: Value) -> Reply {
        Reply {
            body: Some(json!({"answer": answer})),
            ..Default::default()
        }
    }
    let mut bench = Bench::new(question_script(vec![
        QuestionCase {
            edit_asked: None,
            end: QuestionEnd::Answered(echo(json!({"q0": "Blue", "q1": ["A", "B"]}))),
        },
        QuestionCase {
            edit_asked: None,
            end: QuestionEnd::Answered(echo(json!({"q0": "Свой ответ", "q1": ["Другое"]}))),
        },
        QuestionCase {
            edit_asked: Some(|form: &mut Value| {
                form["fields"][0]["options"][0]["label"] = "Синий".into();
            }),
            end: QuestionEnd::Answered(echo(json!({"q0": "Blue"}))),
        },
        QuestionCase {
            edit_asked: Some(|form: &mut Value| {
                let field = form["fields"][0].clone();
                let list = form["fields"].as_array_mut().unwrap();
                for index in 2..5 {
                    let mut field = field.clone();
                    field["key"] = format!("q{index}").into();
                    list.push(field);
                }
            }),
            end: QuestionEnd::Cancelled,
        },
        QuestionCase {
            edit_asked: Some(|form: &mut Value| {
                form["sessionID"] = "global".into();
                form["metadata"] =
                    json!({"kind": "mcp-elicitation", "server": "ask", "message": "Which one?"});
            }),
            end: QuestionEnd::Cancelled,
        },
        QuestionCase {
            edit_asked: None,
            end: QuestionEnd::Cancelled,
        },
        QuestionCase {
            edit_asked: None,
            end: QuestionEnd::ServerCancelled,
        },
        QuestionCase {
            edit_asked: None,
            end: QuestionEnd::Invalid(Reply {
                status: 400,
                body: Some(json!({"_tag": "FormInvalidAnswerError", "message": "bad"})),
                ..Default::default()
            }),
        },
    ]));
    bench.start_ok().await;
    let live = bench.fake.session();

    // Вопрос доходит карточкой, а ответ идёт по ключам формы.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, payload, _) = bench.until_request().await;
    assert!(request.starts_with("frm_"), "{request}");
    assert_eq!(payload["agent"], "orchestrator");
    assert!(
        payload["tool_use_id"]
            .as_str()
            .unwrap()
            .starts_with("call_")
    );
    assert_eq!(payload["questions"].as_array().unwrap().len(), 2);
    assert_eq!(payload["questions"][0]["id"], "q0");
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingAnswer,
            ..
        }
    ));
    let decision = answers(&[("q0", single("Blue")), ("q1", multiple(&["A", "B"]))]);
    assert!(matches!(
        bench.deliver(&request, &decision).await,
        DecisionOutcome::Applied(_)
    ));
    let DecisionOutcome::NotApplied(reason) = bench.deliver(&request, &decision).await else {
        panic!("second answer");
    };
    assert_eq!(reason, "request_not_pending");
    bench.until_finished(input.command_id).await;
    let echo = bench
        .since(mark)
        .into_iter()
        .find(|r| path_of(r).ends_with("/reply"))
        .unwrap();
    assert_eq!(
        echo["body"],
        json!({"answer": {"q0": "Blue", "q1": ["A", "B"]}})
    );
    let echo = bench
        .since(mark)
        .into_iter()
        .find(|r| path_of(r).ends_with("/reply"))
        .unwrap();
    assert_eq!(
        echo["body"],
        json!({"answer": {"q0": "Blue", "q1": ["A", "B"]}})
    );

    // Сервер принял бы неполный ответ и подставил "Unanswered": проверка раньше него.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    let DecisionOutcome::NotApplied(reason) = bench
        .deliver(&request, &answers(&[("q0", single("Blue"))]))
        .await
    else {
        panic!("partial answer");
    };
    assert_eq!(reason, "decision_invalid");
    let DecisionOutcome::NotApplied(reason) = bench.deliver(&request, &allow()).await else {
        panic!("permission on a question");
    };
    assert_eq!(reason, "decision_invalid");
    assert!(matches!(
        bench
            .deliver(
                &request,
                &answers(&[("q0", single("Свой ответ")), ("q1", multiple(&["Другое"]))])
            )
            .await,
        DecisionOutcome::Applied(_)
    ));
    bench.until_finished(input.command_id).await;
    let echo = bench
        .since(mark)
        .into_iter()
        .find(|r| path_of(r).ends_with("/reply"))
        .unwrap();
    assert_eq!(
        echo["body"],
        json!({"answer": {"q0": "Свой ответ", "q1": ["Другое"]}})
    );

    // Подпись видит владелец, значение ждёт сервер.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, payload, _) = bench.until_request().await;
    assert_eq!(payload["questions"][0]["options"][0]["label"], "Синий");
    let decision = answers(&[("q0", single("Синий")), ("q1", multiple(&["A"]))]);
    assert!(matches!(
        bench.deliver(&request, &decision).await,
        DecisionOutcome::Applied(_)
    ));
    bench.until_finished(input.command_id).await;
    let echo = bench
        .since(mark)
        .into_iter()
        .find(|r| path_of(r).ends_with("/reply"))
        .unwrap();
    assert_eq!(echo["body"]["answer"]["q0"], "Blue");

    // Больше четырёх вопросов карточка не показывает, без ответа ход завис бы.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let path = format!("/api/session/{}/form/frm_clone003", live);
    assert_cancelled(&bench, &events, &path);
    assert!(
        bench
            .since(mark)
            .iter()
            .all(|r| !path_of(r).ends_with("/reply"))
    );

    // Формы MCP не вопросы: полей карточка не соберёт.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let path = "/api/session/global/form/frm_clone004".to_owned();
    assert_cancelled(&bench, &events, &path);

    // Отказ без текста кончил бы ход: DELETE всегда с сообщением.
    let mark = bench.fake.requests().len();
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    bench
        .adapter
        .refuse_request(&request, "The turn has ended")
        .await;
    bench.until_finished(input.command_id).await;
    let cancel = bench
        .since(mark)
        .into_iter()
        .find(|r| path_of(r).ends_with("/form/frm_clone005"))
        .unwrap_or_else(|| panic!("form cancel"));
    assert!(
        cancel["query"]
            .as_str()
            .unwrap()
            .contains("message=The+turn+has+ended")
    );
    assert!(
        bench
            .since(mark)
            .iter()
            .all(|r| !path_of(r).ends_with("/reply"))
    );

    // Сервер снял форму сам: карточка закрывается по form.cancelled.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    let events = bench.until_finished(input.command_id).await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RequestClosed { request_id, reason }
            if *request_id == request && reason == "cli_cancelled"
    )));

    // Сервер отверг ответ: без отмены инструмент ждал бы вечно.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (request, ..) = bench.until_request().await;
    let decision = answers(&[("q0", single("Blue")), ("q1", multiple(&["A"]))]);
    let DecisionOutcome::NotApplied(reason) = bench.deliver(&request, &decision).await else {
        panic!("400 is a proven miss");
    };
    assert_eq!(reason, "decision_invalid");
    let cancel = format!("/api/session/{live}/form/frm_clone007");
    tokio::time::timeout(WAIT, async {
        while find_exact(&bench.fake.requests(), "DELETE", &cancel).is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("form cancel");
    bench.until_finished(input.command_id).await;
    bench.close(CloseMode::Graceful).await;
}
fn assert_cancelled(bench: &Bench, events: &[AdapterEvent], path: &str) {
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AdapterEvent::RequestOpened { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "opencode_form_refused",
            required: false,
            ..
        }
    )));
    let requests = bench.fake.requests();
    let cancel = find_exact(&requests, "DELETE", path)
        .unwrap_or_else(|| panic!("form cancel on {path}: {requests:?}"));
    assert!(cancel["query"].as_str().unwrap().contains("message="));
}

// Больше четырёх вопросов карточка не показывает, без ответа ход завис бы. Настоящую форму
// проверяет L2 `real_form_with_five_fields_is_refused_and_the_model_goes_on`.

// Формы MCP не вопросы: полей карточка не соберёт. Настоящую форму от настоящего сервера MCP
// проверяет L2 `real_mcp_elicitation_is_refused_and_the_call_returns`.

// Отказ без текста кончил бы ход: `DELETE` всегда с сообщением.

// Сервер снял форму сам: карточка закрывается по `form.cancelled`.

// Сервер отверг ответ: без отмены инструмент ждал бы вечно.

/// Первый ход записи прерывания: модель зависла, прерывание снимает её.
fn hanging_turn() -> Script {
    Script::from_capture("interrupt", None)
        .first_run()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

fn set_interrupt_reply(script: &mut Script, change: impl FnOnce(&mut Reply)) {
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/interrupt"))
        })
        .unwrap();
    let Step::Expect { reply, .. } = &mut script.steps[position] else {
        unreachable!();
    };
    change(reply);
}

impl Bench {
    async fn interrupt(&mut self) -> InterruptOutcome {
        tokio::time::timeout(WAIT, self.adapter.interrupt())
            .await
            .expect("interrupt must finish")
    }
}

// Прерывание: подтверждение сервера, конец хода приходит обычным событием.
#[tokio::test]
async fn interrupt_is_acknowledged_and_the_turn_ends() {
    let mut bench = Bench::new(hanging_turn());
    bench.start_ok().await;
    let input = bench.input("hang");
    bench.accepted(&input).await;
    assert!(matches!(
        bench.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    bench.until_finished(input.command_id).await;
    let requests = bench.fake.requests();
    let sent = find(&requests, "POST", "/interrupt").expect("interrupt");
    assert_eq!(sent["body"], Value::Null);
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn interrupt_with_nothing_running_is_not_applicable() {
    let mut script = hanging_turn();
    set_interrupt_reply(&mut script, |reply| {
        reply.body = Some(json!({"interrupted": false}));
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("hang");
    bench.accepted(&input).await;
    assert!(matches!(
        bench.interrupt().await,
        InterruptOutcome::NotApplicable
    ));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn interrupt_without_an_answer_is_undetermined() {
    let mut script = hanging_turn();
    set_interrupt_reply(&mut script, |reply| {
        reply.status = 500;
        reply.body = Some(json!({"_tag": "InternalError"}));
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("hang");
    bench.accepted(&input).await;
    assert!(matches!(
        bench.interrupt().await,
        InterruptOutcome::Undetermined
    ));
    bench.close(CloseMode::Graceful).await;
}

/// Запрос потомка и прерывание, которое ничего не сняло: запрос жив на сервере.
fn child_request_with_a_refused_interrupt() -> (Script, String, String) {
    let capture = Script::from_capture("permissions", None);
    let session = session_of(&capture);
    let child = "ses_child00000000000000000000000".to_owned();
    let mut asked = tool_events(&capture, &["permission.asked"]).remove(0);
    asked["data"]["sessionID"] = child.clone().into();
    let request = asked["data"]["id"].as_str().unwrap().to_owned();
    let mut script = capture
        .clone()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit {
                events: vec![
                    json!({"type": "session.created",
                        "data": {"sessionID": child, "parentID": session}}),
                    asked,
                ],
            },
            Step::Expect {
                method: "POST".into(),
                path: format!("/api/session/{session}/interrupt"),
                reply: Reply {
                    body: Some(json!({"interrupted": false})),
                    ..Default::default()
                },
                bind: Default::default(),
            },
        ],
    );
    script.set_route(
        "POST",
        &format!("/api/session/{child}/permission/{request}/reply"),
        vec![reply_204()],
    );
    (script, child, request)
}

// Сервер ничего не прервал, а супервизор оставляет ход и карточки как были: запрос должен
// остаться отвечаемым, иначе решение владельца упрётся в `request_not_pending`. Отказ
// оставшимся даёт конец хода (`on_run_ended`).
#[tokio::test]
async fn interrupt_that_stopped_nothing_keeps_the_open_requests_answerable() {
    let (script, child, request) = child_request_with_a_refused_interrupt();
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    bench.until_request().await;
    assert!(matches!(
        bench.interrupt().await,
        InterruptOutcome::NotApplicable
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(bench.replies().is_empty(), "{:?}", bench.replies());
    let allow = DecisionPayload::Permission {
        behavior: PermissionBehavior::Allow,
        message: None,
    };
    assert!(bench.deliver(&request, &allow).await.is_applied());
    tokio::time::timeout(WAIT, async {
        while bench.replies().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("owner decision");
    let reply = bench.replies().remove(0);
    assert!(path_of(&reply).ends_with(&format!("{child}/permission/{request}/reply")));
    assert_eq!(reply["body"]["decision"], "once");
    bench.close(CloseMode::Graceful).await;
}

// Подтверждённое прерывание сняло запросы само: ответы на них были бы лишними 404.
#[tokio::test]
async fn acknowledged_interrupt_sends_no_refusals() {
    let capture = Script::from_capture("permissions", None);
    let session = session_of(&capture);
    let mut prefix = tool_prefix(&capture);
    let called = prefix.last().unwrap().clone();
    prefix.push(tool_events(&capture, &["permission.asked"]).remove(0));
    let failed = json!({"type": "session.tool.failed", "data": {
        "sessionID": session,
        "assistantMessageID": called["data"]["assistantMessageID"],
        "id": called["data"]["id"],
        "error": {"type": "aborted", "message": "Tool execution interrupted"},
        "executed": false,
    }});
    let mut script = capture
        .clone()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit { events: prefix },
            Step::Expect {
                method: "POST".into(),
                path: format!("/api/session/{session}/interrupt"),
                reply: Reply {
                    body: Some(json!({"interrupted": true})),
                    ..Default::default()
                },
                bind: Default::default(),
            },
            Step::Emit {
                events: vec![
                    failed,
                    json!({"type": "session.execution.interrupted",
                        "data": {"sessionID": session, "reason": "user"}}),
                ],
            },
        ],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    bench.until_request().await;
    assert!(matches!(
        bench.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    let events = bench.until_finished(input.command_id).await;
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AdapterEvent::RequestClosed { .. })),
        "the supervisor has closed the cards: {events:?}"
    );
    refusals_settle().await;
    assert!(bench.replies().is_empty(), "{:?}", bench.replies());
    bench.close(CloseMode::Graceful).await;
}

fn shell_list(session: &str) -> Value {
    json!({"data": [
        {"id": "sh_1", "status": "running", "command": "sleep 171717 # фон",
         "metadata": {"sessionID": session}},
        {"id": "sh_2", "status": "killed", "command": "sleep 181818",
         "metadata": {"sessionID": session}},
        {"id": "sh_3", "status": "running", "command": "чужая команда",
         "metadata": {"sessionID": "ses_stranger"}},
    ]})
}

// Решение 9: фоновые команды прерывание переживают, владелец их видит, снятия нет.
#[tokio::test]
async fn background_shells_survive_the_interrupt_and_are_shown() {
    let mut script = hanging_turn();
    let session = session_of(&script);
    script.set_route(
        "GET",
        "/api/shell",
        vec![Reply {
            body: Some(shell_list(&session)),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("hang");
    bench.accepted(&input).await;
    assert!(matches!(
        bench.interrupt().await,
        InterruptOutcome::Acknowledged
    ));
    bench.until_finished(input.command_id).await;
    let mut warning = None;
    let mut blocks = Vec::new();
    while warning.is_none() {
        let event = bench.event().await;
        if let AdapterEvent::BlockFinal { block_id, text, .. } = &event
            && blocks.contains(block_id)
        {
            warning = Some(text.clone());
        }
        if let AdapterEvent::BlockStarted {
            block_id,
            kind: BlockKind::Warning,
            input_command_id,
            ..
        } = &event
        {
            assert_eq!(*input_command_id, Some(input.command_id));
            blocks.push(*block_id);
        }
    }
    let warning = warning.unwrap();
    assert!(warning.contains("sleep 171717 # фон"), "{warning}");
    assert!(!warning.contains("sleep 181818"), "{warning}");
    assert!(!warning.contains("чужая команда"), "{warning}");
    let requests = bench.fake.requests();
    assert!(requests.iter().all(|request| request["method"] != "DELETE"));
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn interrupt_without_background_shells_shows_nothing() {
    let mut script = hanging_turn();
    script.set_route(
        "GET",
        "/api/shell",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("hang");
    bench.accepted(&input).await;
    bench.interrupt().await;
    bench.until_finished(input.command_id).await;
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));
    tokio::time::timeout(WAIT, async {
        while find(&bench.fake.requests(), "GET", "/api/shell").is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("shell list");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), bench.adapter.next_event())
            .await
            .is_err()
    );
    bench.close(CloseMode::Graceful).await;
}

fn first_terminal(script: &Script) -> usize {
    script
        .steps
        .iter()
        .position(|step| {
            matches!(step, Step::Emit { events } if events.iter().any(|event| {
                event["type"] == "session.execution.succeeded"
            }))
        })
        .unwrap()
}

/// Запись субагента: фоновый потомок закончил, родитель запустился без ввода.
fn background_child() -> Script {
    Script::from_capture("subagent", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

// Решение 8: запуск без ввода принят и приписан последней команде, расход не потерян.
#[tokio::test]
async fn autonomous_run_is_attributed_to_the_last_command() {
    let mut bench = Bench::new(background_child());
    bench.start_ok().await;
    let input = bench.input("delegate");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let mut events = Vec::new();
    loop {
        let event = bench.event().await;
        let done = matches!(event, AdapterEvent::RunFinished { .. });
        events.push(event);
        if done {
            break;
        }
    }
    assert!(
        matches!(
            events.iter().find(|event| matches!(event, AdapterEvent::RunAdopted { .. })),
            Some(AdapterEvent::RunAdopted { input_command_id }) if *input_command_id == input.command_id
        ),
        "{events:?}"
    );
    let adopted = events
        .iter()
        .position(|event| matches!(event, AdapterEvent::RunAdopted { .. }))
        .unwrap();
    // До запуска родителя работает только фоновый потомок: его блоки в дорожке вызова.
    assert!(
        events[..adopted]
            .iter()
            .all(|event| !matches!(event, AdapterEvent::BlockStarted { parent: None, .. })),
        "{events:?}"
    );
    for event in &events {
        if let AdapterEvent::BlockStarted {
            input_command_id, ..
        } = event
        {
            assert_eq!(*input_command_id, Some(input.command_id));
        }
    }
    let Some(AdapterEvent::RunFinished {
        input_command_id,
        usage,
        ..
    }) = events.last()
    else {
        unreachable!();
    };
    assert_eq!(*input_command_id, input.command_id);
    assert!(!usage.is_empty(), "the autonomous run spent tokens");
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));
    bench.close(CloseMode::Graceful).await;
}

/// Запуск без ввода: ход записи, затем начало периода и пауза на вмешательство теста.
fn autonomous_start(steps: Vec<Step>) -> (Script, String) {
    let mut script = two_turns();
    let session = session_of(&script);
    let terminal = first_terminal(&script);
    let Step::Emit { events } = &mut script.steps[terminal] else {
        unreachable!();
    };
    let end = events
        .iter()
        .position(|event| event["type"] == "session.execution.succeeded")
        .unwrap();
    events.truncate(end + 1);
    script.steps.truncate(terminal + 1);
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.inbox.enqueued",
                "data": {"inboxID": "msg_synthetic", "sessionID": session,
                         "item": {"type": "synthetic"}}}),
            json!({"type": "session.execution.started", "data": {"sessionID": session}}),
        ],
    });
    script.steps.extend(steps);
    (script, session)
}

fn step_usage(session: &str, message: &str, input: u64) -> Vec<Value> {
    vec![
        json!({"type": "session.step.started", "data": {
            "sessionID": session, "assistantMessageID": message, "agent": "build",
            "model": {"id": "fake-1", "providerID": "fake"}}}),
        json!({"type": "session.step.ended", "data": {
            "sessionID": session, "assistantMessageID": message, "finish": "stop",
            "tokens": {"input": input, "output": 1, "reasoning": 0,
                       "cache": {"read": 0, "write": 0}}}}),
    ]
}

// Ввод обогнал конец запуска без ввода: период один, конец один, расход весь у нового ввода.
// Кадры периода выдуманы из записанных: запись такой гонки нет.
#[tokio::test]
async fn input_during_an_autonomous_run_shares_its_end() {
    let (mut script, session) = autonomous_start(Vec::new());
    let mut merged = step_usage(&session, "msg_auto", 10);
    merged.push(finish(&session));
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{session}/prompt"),
        reply: Reply {
            body: Some(json!({"data": {"id": "$ID"}})),
            ..Default::default()
        },
        bind: [("$ID".to_owned(), "/id".to_owned())].into_iter().collect(),
    });
    script.steps.push(Step::Emit { events: merged });
    let mut steps = step_usage(&session, "msg_second", 5);
    steps.insert(
        0,
        json!({"type": "session.inbox.enqueued",
            "data": {"inboxID": "$ID", "sessionID": session}}),
    );
    steps.insert(
        1,
        json!({"type": "session.execution.started", "data": {"sessionID": session}}),
    );
    steps.insert(
        2,
        json!({"type": "session.inbox.delivered",
            "data": {"inboxID": "$ID", "sessionID": session}}),
    );
    steps.push(finish(&session));
    script.steps.push(Step::Emit { events: steps });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let first = bench.input("раз");
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;
    loop {
        if matches!(bench.event().await, AdapterEvent::RunAdopted { .. }) {
            break;
        }
    }
    let second = bench.input("два");
    bench.accepted(&second).await;
    let events = bench.until_finished(second.command_id).await;
    let finished: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::RunFinished {
                input_command_id,
                usage,
                ..
            } => Some((*input_command_id, usage.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(finished.len(), 1, "{events:?}");
    assert_eq!(finished[0].0, second.command_id);
    assert_eq!(finished[0].1[0].input_tokens, 15, "both periods counted");
    bench.close(CloseMode::Graceful).await;
}

/// Настоящие кадры `live/merged_autonomous.jsonl`, начиная с этого ввода команды.
fn live_period(session: &str, command: &str, input: &str) -> Vec<Value> {
    let file = std::fs::read_to_string(evidence_path("live/merged_autonomous")).unwrap();
    file.lines()
        .filter_map(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            (record["dir"] == "sse").then(|| record["data"].clone())
        })
        .skip_while(|frame| frame["data"]["inboxID"] != command)
        .map(|frame| {
            let text = frame
                .to_string()
                .replace("ses_01a1934a953571f98f2ea7ff099453bc", session)
                .replace(command, input);
            serde_json::from_str(&text).unwrap()
        })
        .collect()
}

// Смоук, пункт 33: фоновая команда кончилась посреди хода, её `synthetic` доставлен в тот же
// период. Конец один и приписан вводу, второго хода нет.
#[tokio::test]
async fn background_shell_that_ends_during_a_turn_stays_inside_it() {
    let mut script = ready();
    let session = session_of(&script);
    let prompt = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    script.steps.truncate(prompt);
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{session}/prompt"),
        reply: Reply {
            body: Some(json!({"data": {"id": "$ID"}})),
            ..Default::default()
        },
        bind: [("$ID".to_owned(), "/id".to_owned())].into_iter().collect(),
    });
    script.steps.push(Step::Emit {
        events: live_period(&session, "msg_01a193536e71715888e52b9b5dd1d236", "$ID"),
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("дальше");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunAdopted { .. })),
        "{events:?}"
    );
    let AdapterEvent::RunFinished { usage, .. } = events.last().unwrap() else {
        unreachable!();
    };
    assert_eq!(usage[0].input_tokens, 402, "both steps are counted");
    assert_eq!(usage[0].output_tokens, 300);
    assert_eq!(usage[0].cache_read_tokens, 23_010);
    assert_eq!(text_of(&events, "Text").last().unwrap(), "finished");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), bench.adapter.next_event())
            .await
            .is_ok_and(|event| matches!(
                event,
                AdapterEvent::Phase {
                    phase: Phase::AwaitingInput,
                    ..
                }
            ))
    );
    bench.close(CloseMode::Graceful).await;
}

// Запрос в запуске без ввода показать есть кому: ход приписан последней команде.
#[tokio::test]
async fn request_during_an_autonomous_run_reaches_the_owner() {
    let capture = Script::from_capture("permissions", None);
    let asked = tool_events(&capture, &["permission.asked"]).remove(0);
    let mut own = asked.clone();
    let (mut script, session) = autonomous_start(Vec::new());
    own["data"]["sessionID"] = session.clone().into();
    let id = own["data"]["id"].as_str().unwrap().to_owned();
    script.steps.push(Step::Emit { events: vec![own] });
    script.set_route(
        "POST",
        &format!("/api/session/{session}/permission/{id}/reply"),
        vec![reply_204()],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let first = bench.input("раз");
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;
    let (request, ..) = bench.until_request().await;
    assert!(matches!(
        bench.deliver(&request, &allow()).await,
        DecisionOutcome::Applied(_)
    ));
    bench.close(CloseMode::Graceful).await;
}

// Запуск без ввода и без единой команды: приписать некому, но ход не теряется.
#[tokio::test]
async fn autonomous_run_with_no_command_ends_without_a_run() {
    let mut script = ready();
    let session = session_of(&script);
    let prompt = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    script.steps.truncate(prompt);
    script.steps.push(Step::Stall { ms: 300 });
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.execution.started", "data": {"sessionID": session}}),
            finish(&session),
        ],
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Diagnostic {
            kind: "autonomous_run_unattributed",
            required: false,
            ..
        }
    ));
    assert!(matches!(
        bench.event().await,
        AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            ..
        }
    ));
    bench.close(CloseMode::Graceful).await;
}

// Запрос потомка отвечается на его путь.
#[tokio::test]
async fn request_of_a_child_session_goes_to_the_child_path() {
    let capture = Script::from_capture("permissions", None);
    let session = session_of(&capture);
    let child = "ses_child00000000000000000000000".to_owned();
    let mut asked = tool_events(&capture, &["permission.asked"]).remove(0);
    asked["data"]["sessionID"] = child.clone().into();
    let request = asked["data"]["id"].as_str().unwrap().to_owned();
    let mut script = capture
        .clone()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit {
                events: vec![
                    json!({"type": "session.created",
                        "data": {"sessionID": child, "parentID": session}}),
                    asked,
                ],
            },
            Step::Stall { ms: 200 },
            Step::Emit {
                events: vec![finish(&session)],
            },
        ],
    );
    script.set_route(
        "POST",
        &format!("/api/session/{child}/permission/{request}/reply"),
        vec![reply_204()],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let (opened, payload, _) = bench.until_request().await;
    assert_eq!(payload["agent"], "subagent");
    assert!(matches!(
        bench.deliver(&opened, &allow()).await,
        DecisionOutcome::Applied(_)
    ));
    bench.until_finished(input.command_id).await;
    let requests = bench.fake.requests();
    assert!(
        find(
            &requests,
            "POST",
            &format!("{child}/permission/{request}/reply")
        )
        .is_some()
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn refused_request_outside_our_sessions_is_ignored() {
    let capture = Script::from_capture("permissions", None);
    let session = session_of(&capture);
    let mut asked = tool_events(&capture, &["permission.asked"]).remove(0);
    asked["data"]["sessionID"] = "ses_stranger".into();
    let mut script = capture
        .clone()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    replace_events_after_prompt(
        &mut script,
        vec![
            Step::Emit {
                events: vec![asked],
            },
            Step::Emit {
                events: vec![finish(&session)],
            },
        ],
    );
    let mut bench = Bench::new(script);
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    refusals_settle().await;
    assert!(bench.replies().is_empty(), "{:?}", bench.replies());
    bench.close(CloseMode::Graceful).await;
}

/// Соединение реле: сервер OpenCode говорит с брокером через тот же сокет.
struct Relay {
    reader: tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

impl Relay {
    async fn connect(bench: &Bench) -> Self {
        use tokio::io::AsyncWriteExt as _;
        let stream = tokio::net::UnixStream::connect(bench.exec_dir.join("mcp.sock"))
            .await
            .unwrap();
        let (read, mut writer) = stream.into_split();
        let content: Value =
            serde_json::from_str(&bench.env("OPENCODE_CONFIG_CONTENT").unwrap()).unwrap();
        let secret = content["mcp"]["servers"]["canterlot"]["environment"]["CANTERLOT_MCP_SECRET"]
            .as_str()
            .expect("the relay gets the socket secret")
            .to_owned();
        writer
            .write_all(canterlot_worker::adapter::canterlot_mcp::relay_hello(&secret).as_bytes())
            .await
            .unwrap();
        Self {
            reader: tokio::io::BufReader::new(read),
            writer,
        }
    }

    async fn send(&mut self, message: Value) {
        use tokio::io::AsyncWriteExt as _;
        let mut line = message.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
    }

    async fn reply(&mut self) -> Value {
        use tokio::io::AsyncBufReadExt as _;
        let mut line = String::new();
        tokio::time::timeout(WAIT, self.reader.read_line(&mut line))
            .await
            .expect("relay reply")
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn call(&mut self, id: u64, name: &str) {
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": {}},
        }))
        .await;
    }
}

// Набор инструментов и текст бюджета: сервер получает их при подключении реле.
#[tokio::test]
async fn relay_sees_the_preset_tools_and_the_opencode_budget() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    let mut relay = Relay::connect(&bench).await;
    relay
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await;
    let list = relay.reply().await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "canterlot_limits",
            "share_file",
            "canterlot_presets_list",
            "canterlot_preset_save",
            "canterlot_preset_apply",
            "sessions_list",
            "session_inspect",
            "session_send",
            "session_spawn",
            "session_subscribe",
            "session_unsubscribe",
            "session_wait",
            "session_accept",
            "session_interrupt",
            "session_stop",
            "alarm_set",
            "alarm_cancel",
            "alarm_list",
            "nudge_set",
            "nudge_clear",
            "route_preview",
            "spawn_cancel",
            "plan_list",
            "plan_add",
            "plan_update",
            "plan_archive",
            "plan_adopt",
            "release_create",
            "release_list",
            "release_get",
            "release_update",
            "release_stage",
            "release_evidence",
            "release_readiness",
            "history_search",
            "memory_search",
            "memory_get",
            "memory_write",
            "memory_update",
            "memory_delete",
            "secret_request",
            "canterlot_routing_policy",
            "canterlot_spawn_whitelist",
            "canterlot_settings",
            "settings_propose",
            "settings_propose_routing",
            "settings_propose_whitelist",
            "settings_propose_preset",
            "canterlot_opencode_catalog",
            "settings_propose_opencode",
            "job_run",
            "job_status",
            "job_log",
            "job_cancel",
            "jobs_list",
            "runners_list",
            "runner_propose",
            "machine_diagnostics",
            "machine_config_preflight"
        ]
    );
    bench.close(CloseMode::Graceful).await;
}

// Лимиты и пресеты идут через хаб и возвращаются результатом инструмента.
#[tokio::test]
async fn limits_and_preset_calls_go_through_the_broker() {
    let mut bench = Bench::new(session_only());
    bench.start_ok().await;
    let mut relay = Relay::connect(&bench).await;
    relay.call(1, "canterlot_limits").await;
    let event = bench.event().await;
    let AdapterEvent::Limits { call_id } = event else {
        panic!("{event:?}");
    };
    bench
        .adapter
        .agent_call_result(
            call_id,
            AgentCallResult::Ok(json!({"text": "no limit data yet in this session"})),
        )
        .await;
    let answer = relay.reply().await;
    assert_eq!(
        answer["result"]["content"][0]["text"],
        "no limit data yet in this session"
    );
    relay.call(2, "canterlot_presets_list").await;
    let event = bench.event().await;
    let AdapterEvent::AgentCall { call_id, tool, .. } = event else {
        panic!("{event:?}");
    };
    assert_eq!(tool, "presets.list");
    bench
        .adapter
        .agent_call_result(call_id, AgentCallResult::Ok(json!({"presets": []})))
        .await;
    let answer = relay.reply().await;
    assert_eq!(answer["id"], 2);
    assert!(
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("presets"),
        "{answer}"
    );
    bench.close(CloseMode::Graceful).await;
}

/// Запись настоящего сервера с разрывом потока или перезапуском (`recovery.jsonl`).
fn recorded(scenario: &str) -> Script {
    Script::from_capture("recovery", Some(scenario))
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

const RECORDED_SESSION: &str = "ses_0190cafe000070008000000000000001";

#[derive(Debug, Default)]
struct Ledger {
    started: usize,
    deltas: String,
    finals: Vec<String>,
}

/// Что собрал бы хаб: повторный старт или второй финал блока здесь видны.
fn ledger(events: &[AdapterEvent]) -> std::collections::BTreeMap<Uuid, Ledger> {
    let mut blocks = std::collections::BTreeMap::<Uuid, Ledger>::new();
    for event in events {
        match event {
            AdapterEvent::BlockStarted { block_id, .. } => {
                blocks.entry(*block_id).or_default().started += 1;
            }
            AdapterEvent::BlockDelta { block_id, append } => {
                blocks.entry(*block_id).or_default().deltas.push_str(append);
            }
            AdapterEvent::BlockFinal { block_id, text, .. } => {
                blocks
                    .entry(*block_id)
                    .or_default()
                    .finals
                    .push(text.clone());
            }
            _ => {}
        }
    }
    blocks
}

fn assert_each_block_once(events: &[AdapterEvent]) -> Vec<String> {
    let blocks = ledger(events);
    for (id, block) in &blocks {
        assert_eq!(block.started, 1, "{id}: {blocks:?}");
        assert_eq!(block.finals.len(), 1, "{id}: {blocks:?}");
        assert!(
            block.deltas.is_empty() || block.deltas == block.finals[0],
            "the hub checksum would not match: {id}: {blocks:?}"
        );
    }
    let mut texts: Vec<String> = blocks
        .into_values()
        .flat_map(|block| block.finals)
        .collect();
    texts.sort();
    texts
}

fn usage_of(events: &[AdapterEvent]) -> (u64, u64) {
    events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::RunFinished { usage, .. } => Some((
                usage.iter().map(|model| model.input_tokens).sum(),
                usage.iter().map(|model| model.output_tokens).sum(),
            )),
            _ => None,
        })
        .unwrap()
}

fn prompts(bench: &Bench) -> usize {
    bench
        .fake
        .requests()
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/prompt"))
        .count()
}

fn subscriptions(bench: &Bench) -> usize {
    bench
        .fake
        .requests()
        .iter()
        .filter(|request| path_of(request) == "/api/event")
        .count()
}

// Разрыв посреди хода: конец текста, вызов и его результат ушли в разрыв, второй шаг идёт
// уже по новому потоку. Каждый блок один раз, текст целиком, расход без задвоения.
#[tokio::test]
async fn stream_cut_loses_no_block_and_duplicates_none() {
    let mut bench = Bench::new(recorded("cut_midturn"));
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let blocks = assert_each_block_once(&events);
    let call: Value = serde_json::from_str(&blocks[0]).expect("the shell call keeps its input");
    assert_eq!(call["command"], "echo из разрыва");
    assert_eq!(call["description"], "x");
    assert!(
        call["cwd"].as_str().is_some_and(|dir| !dir.is_empty()),
        "the working directory is in the call"
    );
    assert_eq!(
        &blocks[1..],
        ["думаю ", "из разрыва\n", "первый кусок", "после разрыва"]
    );
    assert_eq!(usage_of(&events), (200, 40));
    assert_eq!(prompts(&bench), 1, "no prompt is sent twice");
    assert_eq!(subscriptions(&bench), 2);
    bench.close(CloseMode::Graceful).await;
}

// Конец хода целиком в разрыве: живого терминала не будет, ход закрывает проекция.
#[tokio::test]
async fn stream_cut_over_the_end_of_the_turn_finishes_from_the_projection() {
    let mut bench = Bench::new(recorded("cut_terminal_lost"));
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(assert_each_block_once(&events), ["начало конец"]);
    assert_eq!(usage_of(&events), (100, 20));
    let next = bench.event().await;
    assert!(
        matches!(
            next,
            AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                ..
            }
        ),
        "{next:?}"
    );
    assert_eq!(prompts(&bench), 1);
    bench.close(CloseMode::Graceful).await;
}

// Терминал пришёл уже по новому потоку, а проекция его видела: следующий ввод им не закрыть.
#[tokio::test]
async fn late_terminal_of_a_reconciled_turn_does_not_end_the_next_one() {
    let mut script = recorded("cut_terminal_lost");
    let session = session_of(&script);
    let terminal = json!({
        "type": "session.execution.succeeded",
        "data": {"sessionID": session},
    });
    // Придуманный порядок: этот же кадр настоящий сервер шлёт раньше подписки либо позже.
    script.steps.push(Step::Stall { ms: 300 });
    script.steps.push(Step::Emit {
        events: vec![terminal],
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let drained = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            let event = bench.adapter.next_event().await;
            assert!(
                !matches!(event, AdapterEvent::RunFinished { .. }),
                "{event:?}"
            );
        }
    })
    .await;
    assert!(drained.is_err());
    bench.close(CloseMode::Graceful).await;
}

// Запрос родился в разрыве: карточка открывается по проекции один раз, решение доходит.
#[tokio::test]
async fn permission_asked_in_the_gap_reopens_from_the_projection() {
    let mut bench = Bench::new(recorded("cut_permission"));
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    let (request, payload, events) = bench.until_request().await;
    assert_eq!(payload["command"], "echo разрешение");
    let outcome = bench.deliver(&request, &allow()).await;
    assert!(
        outcome.is_applied(),
        "{outcome:?}: {:?}",
        bench.fake.requests().last()
    );
    let mut events = events;
    events.extend(bench.until_finished(input.command_id).await);
    let opened = events
        .iter()
        .filter(|event| matches!(event, AdapterEvent::RequestOpened { .. }))
        .count();
    assert_eq!(opened, 1);
    assert_each_block_once(&events);
    assert_eq!(prompts(&bench), 1);
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn question_asked_in_the_gap_reopens_from_the_projection() {
    let mut bench = Bench::new(recorded("cut_form"));
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    let (request, payload, _) = bench.until_request().await;
    assert_eq!(payload["questions"][0]["text"], "Какой цвет?");
    let answer = DecisionPayload::Question {
        answers: [("q0".to_owned(), AnswerValue::Single("Синий".into()))]
            .into_iter()
            .collect(),
    };
    assert!(bench.deliver(&request, &answer).await.is_applied());
    bench.until_finished(input.command_id).await;
    let replies = bench.replies();
    assert_eq!(replies[0]["body"], json!({"answer": {"q0": "Синий"}}));
    bench.close(CloseMode::Graceful).await;
}

// Потомок родился в разрыве: о нём знает только список сессий, ответ идёт на его путь.
#[tokio::test]
async fn permission_of_a_child_born_in_the_gap_is_found() {
    let mut bench = Bench::new(recorded("cut_child_permission"));
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    let (request, payload, _) = bench.until_request().await;
    assert_eq!(payload["agent"], "subagent");
    assert!(bench.deliver(&request, &allow()).await.is_applied());
    let replies = bench.replies();
    assert!(
        path_of(&replies[0]).contains("ses_e6f9fe28"),
        "{:?}",
        replies[0]
    );
    bench.close(CloseMode::Graceful).await;
}

// Сервер умер вместе с потоком: это выход, а не разрыв, и повторной подписки не ждём.
#[tokio::test]
async fn dead_server_is_an_exit_not_a_gap() {
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    script.steps.truncate(position + 1);
    script.steps.push(Step::Stall { ms: 100 });
    script.steps.push(Step::Die {
        code: 9,
        kill: true,
    });
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    loop {
        if let AdapterEvent::ProcessExited { signal, .. } = bench.event().await {
            assert_eq!(signal, Some(9));
            break;
        }
    }
    assert_eq!(subscriptions(&bench), 1);
    bench.close(CloseMode::Graceful).await;
}

async fn resumed(scenario: &str) -> (Bench, Vec<AdapterEvent>) {
    let mut script = recorded(scenario);
    script.set_route(
        "PATCH",
        &format!("/api/session/{RECORDED_SESSION}"),
        vec![reply_204()],
    );
    script.set_route(
        "POST",
        &format!("/api/session/{RECORDED_SESSION}/model"),
        vec![reply_204()],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(RECORDED_SESSION.to_owned());
    bench.start_ok().await;
    let mut events = Vec::new();
    while let Ok(event) =
        tokio::time::timeout(Duration::from_millis(300), bench.adapter.next_event()).await
    {
        events.push(event);
    }
    (bench, events)
}

// После SIGKILL инструмент в проекции `running`, а исполнения нет: это сирота. Текст до него
// находится, расход к чужому ходу не приписывается, ввод не повторяется.
#[tokio::test]
async fn restart_closes_the_orphan_tool_and_finds_what_was_lost() {
    let (mut bench, events) = resumed("kill_mid_tool").await;
    let texts = assert_each_block_once(&events);
    assert!(texts.contains(&"до команды".to_owned()), "{texts:?}");
    assert!(
        texts.iter().any(|text| text.contains("прерван")),
        "{texts:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockFinal { summary: Some(summary), .. }
                if summary.ends_with(", interrupted")
        )),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
    );
    assert_eq!(prompts(&bench), 0, "no prompt is sent on resume");
    // Смоук: чтение истории оставляло фазу `generating` у сессии, которая ждёт ввода.
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::Phase { .. })),
        "{events:?}"
    );
    // Следующий ввод: сервер сам закрывает тот же вызов, блок уже закрыт.
    let input = bench.input("дальше");
    bench.accepted(&input).await;
    let next = bench.until_finished(input.command_id).await;
    assert!(
        !next.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockFinal { summary: Some(summary), .. }
                if summary.contains("shell")
        )),
        "{next:?}"
    );
    assert_eq!(assert_each_block_once(&next), ["дальше"]);
    assert_eq!(usage_of(&next), (100, 20), "only the new step");
    bench.close(CloseMode::Graceful).await;
}

// EOF stdin: сервер успел закрыть инструмент сам, сирот нет, но итог надо показать.
#[tokio::test]
async fn restart_after_the_stdin_lease_shows_the_closed_tool() {
    let (mut bench, events) = resumed("eof_mid_tool").await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockFinal { summary: Some(summary), .. }
                if summary.ends_with(", interrupted")
        )),
        "{events:?}"
    );
    assert_each_block_once(&events);
    bench.close(CloseMode::Graceful).await;
}

// SIGKILL посреди текста: проекция пуста, показывать нечего, блоков не появляется.
#[tokio::test]
async fn restart_after_a_kill_in_the_middle_of_a_text_adds_nothing() {
    let (mut bench, events) = resumed("kill_mid_text").await;
    assert!(ledger(&events).is_empty(), "{events:?}");
    bench.close(CloseMode::Graceful).await;
}

// Ввод пережил рестарт в очереди: хаб считает его неопределённым, и следующий ввод не должен
// исполнить его вместе с собой.
#[tokio::test]
async fn restart_cancels_the_input_left_in_the_queue() {
    let (mut bench, events) = resumed("queued_restart").await;
    let requests = bench.fake.requests();
    let cancel = requests
        .iter()
        .find(|request| request["method"] == "DELETE")
        .expect("inbox cancel");
    assert!(path_of(cancel).contains("/inbox/msg_"), "{cancel}");
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockFinal { text, .. } if text.contains("очереди")
        )),
        "{events:?}"
    );
    bench.close(CloseMode::Graceful).await;
}

// Проекция с картинками больше потолка ответа: сверка не падает, а читает страницами мельче.
#[tokio::test]
async fn projection_over_the_body_cap_is_read_in_smaller_pages() {
    let mut script = recorded("kill_mid_tool");
    let path = format!("/api/session/{RECORDED_SESSION}/message");
    let recorded = script.route("GET", &path).expect("recorded").replies[0].clone();
    script.set_route(
        "GET",
        &path,
        vec![
            Reply {
                raw: Some(" ".repeat(65 * 1024 * 1024)),
                ..Default::default()
            },
            recorded,
        ],
    );
    script.set_route(
        "PATCH",
        &format!("/api/session/{RECORDED_SESSION}"),
        vec![reply_204()],
    );
    script.set_route(
        "POST",
        &format!("/api/session/{RECORDED_SESSION}/model"),
        vec![reply_204()],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(RECORDED_SESSION.to_owned());
    bench.start_ok().await;
    let reads: Vec<String> = bench
        .fake
        .requests()
        .iter()
        .filter(|request| path_of(request).ends_with("/message"))
        .map(|request| request["query"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(reads, ["limit=100&order=desc", "limit=25&order=desc"]);
    bench.close(CloseMode::Graceful).await;
}

fn resume_with_history(replies: Vec<Reply>) -> Script {
    let mut script = recorded("kill_mid_tool");
    let path = format!("/api/session/{RECORDED_SESSION}/message");
    script.set_route("GET", &path, replies);
    for (method, tail) in [("PATCH", ""), ("POST", "/model")] {
        script.set_route(
            method,
            &format!("/api/session/{RECORDED_SESSION}{tail}"),
            vec![reply_204()],
        );
    }
    script
}

fn history_reads(bench: &Bench) -> Vec<String> {
    bench
        .fake
        .requests()
        .iter()
        .filter(|request| path_of(request).ends_with("/message"))
        .map(|request| request["query"].as_str().unwrap().to_owned())
        .collect()
}

async fn sees_unreadable_history(bench: &mut Bench) -> bool {
    for _ in 0..8 {
        let event = bench.event().await;
        if matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "history_unreadable",
                required: false,
                ..
            }
        ) {
            return true;
        }
    }
    false
}

// Сообщение крупнее потолка не прочитать и страницей из одного: иначе resume_failed навсегда,
// ход не запустить, и оно не уйдёт из хвоста.
#[tokio::test]
async fn message_over_the_body_cap_does_not_stop_a_resume() {
    let script = resume_with_history(vec![Reply {
        raw: Some(" ".repeat(65 * 1024 * 1024)),
        ..Default::default()
    }]);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(RECORDED_SESSION.to_owned());
    bench.start_ok().await;
    assert_eq!(
        history_reads(&bench),
        [
            "limit=100&order=desc",
            "limit=25&order=desc",
            "limit=6&order=desc",
            "limit=1&order=desc"
        ]
    );
    assert!(sees_unreadable_history(&mut bench).await);
    bench.close(CloseMode::Graceful).await;
}

// То же с сообщением, которое не разбирается: например, глубже предела рекурсии разбора.
#[tokio::test]
async fn message_that_does_not_parse_does_not_stop_a_resume() {
    let script = resume_with_history(vec![Reply {
        raw: Some("{".to_owned()),
        ..Default::default()
    }]);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(RECORDED_SESSION.to_owned());
    bench.start_ok().await;
    assert_eq!(history_reads(&bench).len(), 4);
    assert!(sees_unreadable_history(&mut bench).await);
    bench.close(CloseMode::Graceful).await;
}

// Разрыв потока с таким сообщением в хвосте не снимает сервер посреди хода.
#[tokio::test]
async fn unreadable_message_does_not_end_a_stream_recovery() {
    let mut script = ready();
    let session = session_of(&script);
    script.set_route(
        "GET",
        &format!("/api/session/{session}/message"),
        vec![Reply {
            raw: Some("{".to_owned()),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    bench.adapter.cut_stream();
    let input = bench.input("Привет");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "event_stream_lost",
                ..
            }
        )),
        "{events:?}"
    );
    assert_eq!(subscriptions(&bench), 2);
    bench.close(CloseMode::Graceful).await;
}

// Страница мельче после картинки не должна остаться мелкой: двадцать страниц по одному
// сообщению не дошли бы до начала хода.
#[tokio::test]
async fn history_follows_the_cursor_and_the_page_grows_back() {
    let page = |count: usize, next: &str| Reply {
        body: Some(json!({
            "data": (0..count)
                .map(|n| json!({"type": "user", "id": format!("msg_{next}_{n}")}))
                .collect::<Vec<_>>(),
            "cursor": {"next": next},
        })),
        ..Default::default()
    };
    let script = resume_with_history(vec![
        Reply {
            raw: Some(" ".repeat(65 * 1024 * 1024)),
            ..Default::default()
        },
        page(25, "second"),
        page(3, "end"),
    ]);
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(RECORDED_SESSION.to_owned());
    bench.start_ok().await;
    assert_eq!(
        history_reads(&bench),
        [
            "limit=100&order=desc",
            "limit=25&order=desc",
            "limit=100&cursor=second"
        ]
    );
    bench.close(CloseMode::Graceful).await;
}

// Кадр больше потолка потерян, как при разрыве: инструмент закрывается по проекции.
#[tokio::test]
async fn oversized_frame_is_recovered_from_the_projection() {
    let mut script = recorded("cut_midturn");
    let drop_at = script
        .steps
        .iter()
        .position(|step| matches!(step, Step::DropSse))
        .unwrap();
    script.steps[drop_at] = Step::Frame {
        raw: format!("data: {}\n\n", "x".repeat(65 * 1024 * 1024)),
    };
    script.steps.remove(drop_at + 1);
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "oversized_frame",
                ..
            }
        )),
        "{events:?}"
    );
    assert_eq!(subscriptions(&bench), 1, "the stream stays");
    assert_each_block_once(&events);
    bench.close(CloseMode::Graceful).await;
}

// Кадр не разобран, как и слишком большой: результат инструмента читается из проекции.
#[tokio::test]
async fn undecodable_frame_is_recovered_from_the_projection() {
    let mut script = recorded("cut_midturn");
    let drop_at = script
        .steps
        .iter()
        .position(|step| matches!(step, Step::DropSse))
        .unwrap();
    script.steps[drop_at] = Step::Frame {
        raw: "data: {\"type\":\"session.tool.succ\n\n".to_owned(),
    };
    script.steps.remove(drop_at + 1);
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("начни");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "unparsed_event",
                ..
            }
        )),
        "{events:?}"
    );
    assert_eq!(subscriptions(&bench), 1, "the stream stays");
    assert_each_block_once(&events);
    bench.close(CloseMode::Graceful).await;
}

// Сервер режет строки по UTF-16: половина эмодзи в истории не должна закрыть возобновление.
#[tokio::test]
async fn lone_surrogate_in_history_does_not_stop_a_resume() {
    let mut script = recorded("kill_mid_tool");
    let path = format!("/api/session/{RECORDED_SESSION}/message");
    let recorded = script.route("GET", &path).expect("recorded").replies[0].clone();
    let raw = recorded.body.clone().unwrap().to_string().replacen(
        "\"data\":[{",
        "\"data\":[{\"broken\":\"\\ud83d\",",
        1,
    );
    assert!(raw.contains("\\ud83d"));
    script.set_route(
        "GET",
        &path,
        vec![Reply {
            raw: Some(raw),
            ..Default::default()
        }],
    );
    for (method, tail) in [("PATCH", ""), ("POST", "/model")] {
        script.set_route(
            method,
            &format!("/api/session/{RECORDED_SESSION}{tail}"),
            vec![reply_204()],
        );
    }
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(RECORDED_SESSION.to_owned());
    bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
}

// Ввод, лёгший между чтениями снимка, виден в истории, но не в первом ответе `active`:
// без второго чтения идущий ход закрылся бы как прерванный.
#[tokio::test]
async fn snapshot_reads_the_active_sessions_again_after_the_history() {
    let mut bench = Bench::new(ready());
    bench.start_ok().await;
    bench.adapter.cut_stream();
    let input = bench.input("Привет");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let requests = bench.fake.requests();
    let reads: Vec<&str> = requests
        .iter()
        .map(path_of)
        .filter(|path| path.ends_with("/active") || path.ends_with("/message"))
        .collect();
    assert!(
        reads.len() >= 2 && reads[reads.len() - 1].ends_with("/active"),
        "{reads:?}"
    );
    bench.close(CloseMode::Graceful).await;
}

// Ввод, пришедший в разрыв, не ждёт и не пропадает: сервер жив, события добирает сверка.
#[tokio::test]
async fn input_during_a_reconnect_goes_through() {
    let mut bench = Bench::new(ready());
    bench.start_ok().await;
    bench.adapter.cut_stream();
    let input = bench.input("Привет");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    assert_eq!(prompts(&bench), 1);
    assert_eq!(subscriptions(&bench), 2);
    bench.close(CloseMode::Graceful).await;
}

// Сервер и супервизор умерли вместе: команду прошлого сервера снимает новый запуск по журналу.
#[tokio::test]
async fn resume_stops_the_shell_journalled_by_the_dead_server() {
    use std::os::unix::process::CommandExt as _;
    let mut orphan = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut script = ready();
    let session = session_of(&script);
    script.set_route(
        "GET",
        &format!("/api/session/{session}"),
        vec![Reply {
            body: Some(json!({"data": {"id": session}})),
            ..Default::default()
        }],
    );
    script.set_route(
        "PATCH",
        &format!("/api/session/{session}"),
        vec![reply_204()],
    );
    script.set_route(
        "POST",
        &format!("/api/session/{session}/model"),
        vec![reply_204()],
    );
    script.set_route(
        "GET",
        &format!("/api/session/{session}/message"),
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    let journal = bench
        .fake
        .dir
        .path()
        .join("data/opencode/shells")
        .join(format!("{session}.json"));
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let ticks = canterlot_worker::containment::start_ticks(orphan.id()).unwrap();
    std::fs::write(
        &journal,
        json!([{"pid": orphan.id(), "start_ticks": ticks}]).to_string(),
    )
    .unwrap();
    bench.spec.native_conversation_id = Some(session);
    bench.start_ok().await;
    // Статус забирает уборка соседних тестов: смотрим на сам процесс.
    let pid = orphan.id();
    let stopped = tokio::time::timeout(WAIT, async {
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let state = stat
                .rfind(')')
                .and_then(|end| stat[end + 1..].trim_start().chars().next());
            if matches!(state, None | Some('Z' | 'X')) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    stopped.await.expect("the orphan is stopped");
    let _ = orphan.wait();
    assert!(!journal.exists());
    bench.close(CloseMode::Graceful).await;
}

/// Записанный ход, конец которого заменён отказом.
fn failing_turn(error: Value) -> Script {
    let mut script = ready();
    for step in &mut script.steps {
        let Step::Emit { events } = step else {
            continue;
        };
        for event in events {
            if event["type"] == "session.execution.succeeded" {
                event["type"] = "session.execution.failed".into();
                event["data"]["error"] = error.clone();
            }
        }
    }
    script
}
impl Bench {
    async fn until(&mut self, wanted: impl Fn(&AdapterEvent) -> bool) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        loop {
            let event = self.event().await;
            let done = wanted(&event);
            events.push(event);
            if done {
                return events;
            }
        }
    }
}

impl Bench {
    async fn compact(&mut self, command: Uuid) -> CompactOutcome {
        tokio::time::timeout(WAIT, self.adapter.compact(command))
            .await
            .expect("compact must finish")
    }
}

fn limit_of(events: &[AdapterEvent]) -> Option<LimitFact> {
    events.iter().find_map(|event| match event {
        AdapterEvent::Limit(fact) => Some(fact.clone()),
        _ => None,
    })
}

fn reset_in(fact: &LimitFact, wait: u64) -> bool {
    let LimitFact::Reached {
        resets_at_ms: Some(at),
        ..
    } = fact
    else {
        return false;
    };
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    at.abs_diff(now + wait) < 60_000
}

// Отказы хода на общем стенде: предел, чужая ошибка, протухший вход и переполнение.
#[tokio::test]
async fn failed_turns_name_their_cause() {
    let mut bench = bench_with_turns(vec![
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.quota", "message": "Go usage limit reached", "status": 429,
                "retryAfterMs": 3_600_000})),
        ),
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.go-limit",
                "message": "OpenCode Go usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.",
                "status": 429, "retryAfterMs": 3_600_000})),
        ),
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.free-limit", "message": "Free usage limit reached",
                "status": 429, "retryAfterMs": 80_814_000})),
        ),
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.internal", "message": "секрет провайдера"})),
        ),
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.auth", "message": "invalid api key", "status": 401})),
        ),
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.invalid-request", "message": "prompt is too long", "status": 400})),
        ),
    ]);
    bench.start_ok().await;

    // Квота Go — достигнутый предел на пять часов.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let fact = limit_of(&events).expect("limit fact");
    assert!(matches!(
        fact,
        LimitFact::Reached {
            window: LimitWindow::FiveHour,
            ..
        }
    ));
    assert!(reset_in(&fact, 3_600_000), "{fact:?}");
    assert_eq!(text_of(&events, "Error").len(), 1);

    // Тот же отказ Go в 2.2.5 и 2.2.6: свой тип вместо `provider.quota` (живой кадр).
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let fact = limit_of(&events).expect("limit fact");
    assert!(reset_in(&fact, 3_600_000), "{fact:?}");
    assert_eq!(text_of(&events, "Error").len(), 1);

    // Бесплатный предел ждёт в длинном окне.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(matches!(
        limit_of(&events),
        Some(LimitFact::ModelReached {
            model,
            window: LimitWindow::Weekly,
            ..
        }) if model == "fake/fake-1"
    ));

    // Чужой сбой не предел и называет только свой вид.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(limit_of(&events), None);
    let more = bench
        .until(|event| matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "provider_failure"))
        .await;
    let Some(AdapterEvent::Diagnostic {
        event_type,
        required,
        ..
    }) = more.last()
    else {
        panic!("diagnostic");
    };
    assert_eq!(event_type, "provider.internal");
    assert!(!required);

    // Протухший вход останавливает сессию со своей причиной.
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(
        text_of(&events, "Error").len(),
        1,
        "the owner sees the text"
    );
    let more = bench
        .until(|event| matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "auth_required"))
        .await;
    assert!(matches!(
        more.last(),
        Some(AdapterEvent::Diagnostic { required: true, .. })
    ));

    // Переполнение, которое сервер не смог отыграть, исчерпывает контекст.
    let input = bench.input("x");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    bench
        .until(|event| matches!(event, AdapterEvent::ContextExhausted))
        .await;
    bench.close(CloseMode::Graceful).await;
}

// 1.77.0 приняла именованный недельный отказ Go за пятичасовое окно со сроком из подсказки
// повтора: окно называет само сообщение, а `retryAfterMs` сроком сброса не является.
#[tokio::test]
async fn go_named_weekly_and_monthly_refusals_keep_their_window_without_a_reset() {
    let mut bench = bench_with_turns(vec![
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.go-limit",
                "message": "OpenCode Go weekly usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.",
                "status": 429,
                "retryAfterMs": 3_600_000,
            })),
        ),
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.go-limit",
                "message": "OpenCode Go monthly usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.",
                "status": 429,
                "retryAfterMs": 80_814_000,
            })),
        ),
    ]);
    bench.start_ok().await;
    for window in [LimitWindow::Weekly, LimitWindow::Monthly] {
        let input = bench.input("x");
        bench.accepted(&input).await;
        let events = bench.until_finished(input.command_id).await;
        let fact = limit_of(&events).expect("limit fact");
        assert_eq!(
            fact,
            LimitFact::Reached {
                window,
                resets_at_ms: None,
            }
        );
    }
    bench.close(CloseMode::Graceful).await;
}

// Тот же отказ Go в 2.2.5 и 2.2.6: свой тип вместо `provider.quota` (живой кадр 09.11.2026).

// 2.4.6 отличает неактивную подписку OpenCode Go от протухшего входа: вход заново не поможет,
// поэтому сессия останавливается своей причиной, а не `auth_required` и не лимитом со сроком.
#[tokio::test]
async fn go_access_refusal_stops_the_session_with_its_own_reason() {
    let mut bench = bench_with_turns(vec![(
        None,
        TurnEnd::Failed(json!({
            "type": "provider.go-access",
            "message": "An active OpenCode Go subscription is required to use OpenCode Go models.",
            "status": 403,
            "response": {"body": "{\"error\":{\"type\":\"permission_error\",\
                \"message\":\"An active OpenCode Go subscription is required to use OpenCode Go models.\",\
                \"metadata\":{\"workspace\":\"wrk_go\",\"reason\":\"ended\"}}}"}
        })),
    )]);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(limit_of(&events), None, "неактивная подписка — не лимит");
    let errors = text_of(&events, "Error");
    assert_eq!(errors.len(), 1, "владелец видит причину");
    assert!(
        errors[0].contains("Подписка OpenCode Go не активна"),
        "{errors:?}"
    );
    assert!(
        errors[0].contains("OpenCode Console"),
        "владельцу назван шаг: {errors:?}"
    );
    let more = bench
        .until(|event| matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "provider_go_access"))
        .await;
    let Some(AdapterEvent::Diagnostic {
        event_type,
        required,
        ..
    }) = more.last()
    else {
        panic!("diagnostic");
    };
    assert_eq!(event_type, "provider_go_access");
    assert!(required, "без входа в аккаунт ход не пройдёт");
    bench.close(CloseMode::Graceful).await;
}

// Пустой баланс API OpenCode отдаёт как `provider.quota`, но это не окно подписки:
// ход останавливается причиной оплаты, без факта лимита и без повторной отправки ввода.
#[tokio::test]
async fn depleted_api_balance_stops_with_provider_billing_without_a_limit() {
    let canonical = "credit_balance_exhausted: You have no credits remaining. Add credits at https://platform.openai.com/settings/organization/billing/ or choose another model.";
    let mut bench = bench_with_turns(vec![
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.quota",
                "message": canonical,
                "status": 429,
                "retryAfterMs": 1_800_000,
            })),
        ),
        (
            None,
            TurnEnd::Failed(json!({
                "type": "provider.quota",
                "message": "Upstream request failed",
                "status": 429,
                "response": {"body": "{\"error\":{\"code\":\"credit_balance_exhausted\",\"message\":\"synthetic body secret\"}}"},
            })),
        ),
    ]);
    bench.start_ok().await;
    for structured in [false, true] {
        let input = bench.input("x");
        let before = bench.fake.requests().len();
        bench.accepted(&input).await;
        let events = bench.until_finished(input.command_id).await;
        assert_eq!(limit_of(&events), None, "structured={structured}");
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, AdapterEvent::Limit(_) | AdapterEvent::Retry { .. })),
            "no limit or retry event: {events:?}"
        );
        let errors = text_of(&events, "Error");
        assert_eq!(errors.len(), 1, "structured={structured}: {errors:?}");
        assert!(
            errors[0].contains("credit_balance_exhausted: You have no credits remaining."),
            "{errors:?}"
        );
        if structured {
            assert_eq!(
                errors[0],
                "Ошибка OpenCode (provider.quota): credit_balance_exhausted: You have no credits remaining. Upstream request failed"
            );
        } else {
            assert!(errors[0].contains("Add credits at"), "{errors:?}");
        }
        assert!(!errors[0].contains("synthetic body secret"), "{errors:?}");
        let run_end = events
            .iter()
            .position(|event| matches!(event, AdapterEvent::RunFinished { .. }))
            .expect("run end");
        let error_before = events.iter().position(|event| {
            matches!(event, AdapterEvent::BlockFinal { text, .. }
                if text.contains("credit_balance_exhausted"))
        });
        assert!(error_before.is_some_and(|at| at < run_end), "{events:?}");
        let AdapterEvent::RunFinished {
            end,
            error_category,
            ..
        } = &events[run_end]
        else {
            panic!("not a run end");
        };
        assert_eq!(*end, canterlot_worker::adapter::RunEnd::Failed);
        assert_eq!(error_category.as_deref(), Some("billing_error"));
        let more = bench
            .until(|event| matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "provider_billing"))
            .await;
        assert!(
            more.iter()
                .all(|event| !matches!(event, AdapterEvent::Limit(_) | AdapterEvent::Retry { .. }))
        );
        assert!(matches!(
            more.last(),
            Some(AdapterEvent::Diagnostic {
                kind,
                event_type,
                required: true,
                ..
            }) if *kind == "provider_billing" && event_type.as_str() == "provider_billing"
        ));
        let sent = bench.since(before);
        let prompts = sent
            .iter()
            .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/prompt"))
            .count();
        assert_eq!(prompts, 1, "no extra prompt sent: {sent:?}");
    }
    bench.close(CloseMode::Graceful).await;
}

// Регион аккаунта OpenCode: сервер отдаёт 403 `RegionError`, а любой 401/403 приходит типом
// `provider.auth`. Вход тут в порядке, и предлагать его заново нельзя.
#[tokio::test]
async fn region_refusal_stops_the_session_with_its_own_reason() {
    let mut bench = bench_with_turns(vec![(
        None,
        TurnEnd::Failed(json!({
            "type": "provider.auth",
            "message": "RegionError: This model is not available in your country",
            "status": 403,
        })),
    )]);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    let more = bench
        .until(|event| matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "provider_region"))
        .await;
    let Some(AdapterEvent::Diagnostic {
        event_type,
        required,
        ..
    }) = more.last()
    else {
        panic!("diagnostic");
    };
    assert_eq!(event_type, "provider_region");
    assert!(required, "без правки региона ход не пройдёт");
    assert!(
        more.iter()
            .all(|event| !matches!(event, AdapterEvent::Diagnostic { kind, .. } if *kind == "auth_required")),
        "вход заново не предлагается"
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn failed_compaction_with_an_overflow_exhausts_the_context_after_the_turn() {
    let mut script = failing_turn(json!({"type": "unknown", "message": "после сжатия"}));
    let position = script
        .steps
        .iter()
        .rposition(|step| matches!(step, Step::Emit { .. }))
        .unwrap();
    let session = session_of(&script);
    if let Step::Emit { events } = &mut script.steps[position] {
        // Придуманный кадр: отказа автоматического сжатия нет в записях.
        let last = events.len() - 1;
        events.insert(
            last,
            json!({"type": "session.compaction.failed", "data": {
                "sessionID": session, "reason": "auto",
                "error": {"type": "provider.invalid-request", "message": "prompt is too long"}}}),
        );
    }
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ContextExhausted))
    );
    bench
        .until(|event| matches!(event, AdapterEvent::ContextExhausted))
        .await;
    bench.close(CloseMode::Graceful).await;
}

// Запрос к модели повторяет сервер: со стороны адаптера это фаза, ввод уходит один раз.
#[tokio::test]
async fn retry_of_the_server_sends_no_second_prompt() {
    let mut script = ready();
    let session = session_of(&script);
    let position = script
        .steps
        .iter()
        .rposition(|step| matches!(step, Step::Emit { .. }))
        .unwrap();
    if let Step::Emit { events } = &mut script.steps[position] {
        let end = events
            .iter()
            .position(|event| event["type"] == "session.execution.succeeded")
            .unwrap();
        events.insert(
            end,
            json!({"type": "session.retry.scheduled", "data": {
                "sessionID": session, "assistantMessageID": "msg_1", "attempt": 2, "at": 1,
                "error": {"type": "provider.rate-limit", "message": "slow down", "status": 429}}}),
        );
    }
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let input = bench.input("x");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Retry { info } if info.attempt == 2 && info.category == "rate_limit" && info.http_status == 429
    )));
    assert!(text_of(&events, "Error").is_empty());
    let prompts = bench
        .fake
        .requests()
        .iter()
        .filter(|request| path_of(request).ends_with("/prompt"))
        .count();
    assert_eq!(prompts, 1);
    bench.close(CloseMode::Graceful).await;
}

// Запись целиком: два отказа подряд, сжатие, следующий ввод проходит.
#[tokio::test]
async fn same_refusal_twice_offers_compaction_and_compaction_clears_it() {
    let mut bench = Bench::new(opencode::stuck_compaction_script());
    let started = bench.start_ok().await;
    let one = bench.input("one");
    bench.accepted(&one).await;
    let first = bench.until_finished(one.command_id).await;
    assert!(
        !first
            .iter()
            .any(|event| matches!(event, AdapterEvent::SessionStuck))
    );
    let two = bench.input("two");
    bench.accepted(&two).await;
    bench.until_finished(two.command_id).await;
    bench
        .until(|event| matches!(event, AdapterEvent::SessionStuck))
        .await;
    let command = Uuid::now_v7();
    let id = format!("msg_{}", command.simple());
    let path = format!(
        "/api/session/{}/message/{id}",
        started.native_conversation_id
    );
    let projection = |status| {
        json!({"data": {
            "id": id, "type": "compaction", "reason": "manual", "status": status
        }})
    };
    // Проекция становится окончательной только после того, как тест получил итог периода.
    bench
        .fake
        .set_override("GET", &path, &projection("running"));
    assert_eq!(bench.compact(command).await, CompactOutcome::Accepted);
    let mut adopted_finished = false;
    let mut compacted = false;
    let mut compaction = Vec::new();
    while !adopted_finished || !compacted {
        let event = bench.event().await;
        match &event {
            AdapterEvent::RunFinished {
                input_command_id,
                end,
                ..
            } if *input_command_id == two.command_id => {
                assert!(matches!(end, RunEnd::Completed));
                adopted_finished = true;
                bench
                    .fake
                    .set_override("GET", &path, &projection("completed"));
            }
            AdapterEvent::Compacted { ok } => {
                assert!(*ok);
                compacted = true;
            }
            _ => {}
        }
        compaction.push(event);
    }
    assert!(matches!(
        compaction.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert!(compaction.iter().any(|event| matches!(
        event,
        AdapterEvent::Phase {
            phase: Phase::ContextMaintenance,
            ..
        }
    )));
    let three = bench.input("three");
    bench.accepted(&three).await;
    let events = bench.until_finished(three.command_id).await;
    assert!(text_of(&events, "Error").is_empty());
    let requests = bench.fake.requests();
    let compact = find(&requests, "POST", "/compact").expect("compaction request");
    assert_eq!(compact["body"]["delivery"], "queue");
    assert_eq!(compact["body"]["id"], id);
    bench.close(CloseMode::Graceful).await;
}

fn synthetic_compaction(command: Uuid) -> (Script, String, Value) {
    let mut script = session_only();
    let session = session_of(&script);
    let id = format!("msg_{}", command.simple());
    let path = format!("/api/session/{session}");
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("{path}/compact"),
        reply: Reply {
            body: Some(json!({"data": {"id": id, "type": "compaction"}})),
            ..Default::default()
        },
        bind: Default::default(),
    });
    let terminal = json!({
        "type": "session.compaction.ended",
        "durable": {"aggregateID": session, "seq": 26, "version": 1},
        "data": {"sessionID": session, "reason": "manual",
            "model": {"providerID": "fake", "id": "tiny"}, "text": "Summary",
            "tokens": {"input": 70, "output": 15}, "cost": 0}
    });
    (script, session, terminal)
}

#[tokio::test]
async fn g2_377_idless_terminal_rereads_on_live_stream_and_settles_once() {
    let command = Uuid::now_v7();
    let (mut script, session, terminal) = synthetic_compaction(command);
    let id = format!("msg_{}", command.simple());
    let message_path = format!("/api/session/{session}/message/{id}");
    let start = json!({
        "type": "session.compaction.started",
        "durable": {"aggregateID": session, "seq": 25, "version": 1},
        "data": {"sessionID": session, "reason": "manual", "inputID": id}
    });
    script.steps.push(Step::Emit {
        events: vec![start.clone(), terminal.clone()],
    });
    script.set_route(
        "GET",
        &message_path,
        vec![
            Reply {
                body: Some(json!({"data": {
                    "id": "msg_b", "type": "compaction", "reason": "manual", "status": "failed"
                }})),
                ..Default::default()
            },
            Reply {
                body: Some(json!({"data": {
                    "id": id, "type": "compaction", "reason": "manual", "status": "completed"
                }})),
                ..Default::default()
            },
        ],
    );
    script.steps.push(Step::AwaitSubscription { count: 2 });
    script.steps.push(Step::Emit {
        events: vec![
            start,
            terminal,
            json!({"type": "session.compaction.started",
                "durable": {"aggregateID": session, "seq": 27, "version": 1},
                "data": {"sessionID": session, "reason": "auto"}}),
            json!({"type": "session.compaction.ended",
                "durable": {"aggregateID": session, "seq": 28, "version": 1},
                "data": {"sessionID": session, "reason": "auto"}}),
        ],
    });

    let mut bench = Bench::new(script);
    let started = bench.start_ok().await;
    assert_eq!(bench.compact(command).await, CompactOutcome::Accepted);
    let mut events = bench
        .until(|event| matches!(event, AdapterEvent::Compacted { .. }))
        .await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert_eq!(subscriptions(&bench), 1);
    let live_message_path = format!(
        "/api/session/{}/message/{id}",
        started.native_conversation_id
    );
    assert_eq!(
        bench
            .fake
            .requests()
            .iter()
            .filter(|request| request["method"] == "GET" && path_of(request) == live_message_path)
            .count(),
        2
    );

    bench.adapter.cut_stream();
    events.extend(
        bench
            .until(|event| {
                matches!(
                    event,
                    AdapterEvent::CompactionFinished {
                        manual: false,
                        ok: true,
                        ..
                    }
                )
            })
            .await,
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::CompactionStarted { manual: true }))
            .count(),
        1
    );
    assert_eq!(subscriptions(&bench), 2);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::Compacted { .. }))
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
                    ok: true,
                    ..
                }
            ))
            .count(),
        1
    );
    assert_eq!(
        bench
            .fake
            .requests()
            .iter()
            .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/compact"))
            .count(),
        1
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn g2_377_recovers_after_four_unsuccessful_reads_on_idle_stream() {
    let command = Uuid::now_v7();
    let (mut script, session, terminal) = synthetic_compaction(command);
    let id = format!("msg_{}", command.simple());
    script.steps.push(Step::Emit {
        events: vec![terminal, finish(&session)],
    });
    script.set_route(
        "GET",
        &format!("/api/session/{session}/message/{id}"),
        vec![
            Reply {
                status: 503,
                ..Default::default()
            },
            Reply {
                status: 404,
                ..Default::default()
            },
            Reply {
                body: Some(json!({"data": {
                    "id": id, "type": "compaction", "reason": "manual", "status": "running"
                }})),
                ..Default::default()
            },
            Reply {
                body: Some(json!({"data": {
                    "id": "msg_b", "type": "compaction", "reason": "manual", "status": "failed"
                }})),
                ..Default::default()
            },
            Reply {
                body: Some(json!({"data": {
                    "id": id, "type": "compaction", "reason": "manual", "status": "completed"
                }})),
                ..Default::default()
            },
        ],
    );

    let mut bench = Bench::new(script);
    let started = bench.start_ok().await;
    assert_eq!(bench.compact(command).await, CompactOutcome::Accepted);
    let events = tokio::time::timeout(
        Duration::from_secs(20),
        bench.until(|event| matches!(event, AdapterEvent::Compacted { .. })),
    )
    .await
    .expect("a delayed authoritative projection must settle the request");
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert_eq!(subscriptions(&bench), 1);
    let requests = bench.fake.requests();
    let path = format!(
        "/api/session/{}/message/{id}",
        started.native_conversation_id
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "GET" && path_of(request) == path)
            .count(),
        5
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/compact"))
            .count(),
        1
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn g2_377_shutdown_cancels_pending_compaction_lookup() {
    let command = Uuid::now_v7();
    let (mut script, session, terminal) = synthetic_compaction(command);
    let id = format!("msg_{}", command.simple());
    script.steps.push(Step::Emit {
        events: vec![terminal],
    });
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: format!("/api/session/{session}/message/{id}"),
        reply: Reply {
            status: 503,
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({"type": "session.compaction.started",
            "data": {"sessionID": session, "reason": "auto"}})],
    });
    let mut bench = Bench::new(script);
    let started = bench.start_ok().await;
    assert_eq!(bench.compact(command).await, CompactOutcome::Accepted);
    let events = bench
        .until(|event| matches!(event, AdapterEvent::CompactionStarted { manual: false }))
        .await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::Compacted { .. }))
    );
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;
    let requests = bench.fake.requests();
    let path = format!(
        "/api/session/{}/message/{id}",
        started.native_conversation_id
    );
    assert!(find_exact(&requests, "GET", &path).is_some());
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/compact"))
            .count(),
        1
    );
}

#[tokio::test]
async fn g2_397_delayed_compaction_receipt_preserves_newer_failure_streak() {
    let compact = Uuid::now_v7();
    let (mut script, session, terminal) = synthetic_compaction(compact);
    let id = format!("msg_{}", compact.simple());
    let failure = json!({"type": "provider.invalid-request", "message": "Same refusal"});
    let turns = turns_script(vec![
        (None, TurnEnd::Failed(failure.clone())),
        (None, TurnEnd::Failed(failure)),
    ]);
    script.steps.push(Step::Emit {
        events: vec![terminal, finish(&session)],
    });
    script
        .steps
        .extend(turns.steps.into_iter().skip(session_only().steps.len()));
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "session.compaction.started",
            "data": {"sessionID": session, "reason": "auto"}
        })],
    });

    let mut bench = Bench::new(script);
    let started = bench.start_ok().await;
    let path = format!(
        "/api/session/{}/message/{id}",
        started.native_conversation_id
    );
    let projection = |status| {
        json!({"data": {
            "id": id, "type": "compaction", "reason": "manual", "status": status
        }})
    };
    bench
        .fake
        .set_override("GET", &path, &projection("running"));
    assert_eq!(bench.compact(compact).await, CompactOutcome::Accepted);
    bench
        .until(|event| {
            matches!(
                event,
                AdapterEvent::CompactionFinished {
                    manual: true,
                    ok: true,
                    ..
                }
            )
        })
        .await;
    bench
        .until(|event| {
            matches!(
                event,
                AdapterEvent::Phase {
                    phase: Phase::AwaitingInput,
                    ..
                }
            )
        })
        .await;

    let first = bench.input("B");
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;
    bench
        .fake
        .set_override("GET", &path, &projection("completed"));
    let receipt = bench
        .until(|event| matches!(event, AdapterEvent::Compacted { .. }))
        .await;
    assert!(matches!(
        receipt.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert!(
        !receipt
            .iter()
            .any(|event| matches!(event, AdapterEvent::SessionStuck))
    );

    let second = bench.input("C");
    bench.accepted(&second).await;
    let mut events = bench.until_finished(second.command_id).await;
    events.extend(
        bench
            .until(|event| matches!(event, AdapterEvent::CompactionStarted { manual: false }))
            .await,
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::SessionStuck)),
        "late compact receipt erased the newer failure streak"
    );
    assert_eq!(prompts(&bench), 2);
    assert_eq!(subscriptions(&bench), 1);
    bench.close(CloseMode::Graceful).await;
}

async fn compact_recovers_after_instruction_relaunch(fallback: bool) {
    let compact = Uuid::now_v7();
    let (mut script, session, terminal) = synthetic_compaction(compact);
    let id = format!("msg_{}", compact.simple());
    let path = format!("/api/session/{session}/message/{id}");
    script.steps.push(Step::Emit {
        events: vec![terminal, finish(&session)],
    });
    script.steps.push(Step::Expect {
        method: "GET".into(),
        path: path.clone(),
        reply: Reply {
            status: 503,
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({
            "type": "session.compaction.started", "data": {"sessionID": session, "reason": "auto"}
        })],
    });
    let (mut script, native_session) = resumable(script);
    script.steps.retain(|step| {
        !matches!(step,
            Step::Expect { path, method, .. } if method == "POST" && path == "/api/session"
        )
    });
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(native_session);
    bench.spec.instructions = instructions(InstructionMode::Owner, "");
    let started = bench.start_ok().await;
    assert_eq!(bench.compact(compact).await, CompactOutcome::Accepted);
    bench
        .until(|event| matches!(event, AdapterEvent::CompactionStarted { manual: false }))
        .await;

    let (mut replacement, _) = resumable(session_only());
    replacement.set_route(
        "GET",
        &path,
        vec![Reply {
            body: Some(json!({"data": {
                "id": id, "type": "compaction", "reason": "manual", "status": "completed"
            }})),
            ..Default::default()
        }],
    );
    replacement.set_route(
        "POST",
        &format!("/api/session/{session}/prompt"),
        vec![Reply {
            status: 400,
            body: Some(json!({"_tag": "InvalidRequestError"})),
            ..Default::default()
        }],
    );
    bench.fake.rewrite(replacement);
    if fallback {
        let flag = bench.fake.dir.path().join("fail-next");
        let wrapper = std::fs::read_to_string(&bench.fake.exe).unwrap();
        std::fs::write(
            &bench.fake.exe,
            wrapper.replacen(
                "exec ",
                &format!(
                    "if [ -f '{0}' ]; then mv '{0}' '{0}.used'; exit 3; fi\nexec ",
                    flag.display()
                ),
                1,
            ),
        )
        .unwrap();
        std::fs::write(flag, "").unwrap();
    }
    let before = bench.fake.requests().len();
    let mut input = bench.input("B");
    input.settings = Some(instructions_change(preset("Текст", 1)));
    let reason = if fallback {
        "instructions_change_failed"
    } else {
        "InvalidRequestError"
    };
    assert!(
        matches!(bench.transmit(&input).await, TransmitOutcome::Rejected(actual) if actual == reason)
    );
    let pids = bench.fake.pids();
    assert_eq!(pids.len(), 1);
    assert_ne!(pids[0], started.cli_pid);
    assert_eq!(subscriptions(&bench), 2);
    let events = tokio::time::timeout(
        Duration::from_secs(8),
        bench.until(|event| matches!(event, AdapterEvent::Compacted { .. })),
    )
    .await
    .expect("replacement server did not reconcile the pending compaction");
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: true })
    ));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
    );
    assert!(find_exact(&bench.since(before), "GET", &path).is_some());
    assert_eq!(
        bench
            .fake
            .requests()
            .iter()
            .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/compact"))
            .count(),
        1
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn g2_397_pending_compact_recovers_after_relaunch_and_prompt_rejection() {
    compact_recovers_after_instruction_relaunch(false).await;
}

#[tokio::test]
async fn g2_397_pending_compact_recovers_after_successful_instruction_fallback() {
    compact_recovers_after_instruction_relaunch(true).await;
}

// Настоящая последовательность `live/invalid_request_stuck.jsonl`: отказ сжатия закрывает период
// как успешный, блока ошибки хода нет, текст провайдера показывает только сжатие.
/// Сжатия на общем стенде: ходы идут, сжатие отвечает, конец закрывает ход.
/// Последний случай оставляет ход висеть и закрывается силой.
fn compaction_script() -> Script {
    let template = ready();
    let session = session_of(&template);
    let mut script = session_only();
    script.set_route(
        "POST",
        &format!("/api/session/{session}/compact"),
        vec![Reply {
            status: 409,
            body: Some(json!({"_tag": "ConflictError"})),
            ..Default::default()
        }],
    );
    let failed = |id: &str, error: Value| {
        vec![
            json!({"type": "session.execution.started", "data": {"sessionID": session}}),
            json!({"type": "session.compaction.started", "data": {
                "sessionID": session, "reason": "manual", "inputID": id}}),
            json!({"type": "session.compaction.failed", "data": {
                "sessionID": session, "reason": "manual", "inputID": id, "error": error}}),
        ]
    };
    for (n, compact) in ["msg_compact000", "msg_compact001"].into_iter().enumerate() {
        let recorded = format!("msg_clone{n:03}");
        script.steps.push(Step::Expect {
            method: "POST".into(),
            path: format!("/api/session/{session}/prompt"),
            reply: Reply {
                body: Some(json!({"data": {"id": recorded}})),
                ..Default::default()
            },
            bind: [(recorded.clone(), "/id".to_owned())].into_iter().collect(),
        });
        script.steps.push(Step::Emit {
            events: vec![
                json!({"type": "session.inbox.enqueued",
                    "data": {"inboxID": recorded, "sessionID": session}}),
                json!({"type": "session.inbox.delivered",
                    "data": {"inboxID": recorded, "sessionID": session}}),
            ],
        });
        script.steps.push(Step::Emit {
            events: vec![finish(&session)],
        });
        script.steps.push(Step::Expect {
            method: "POST".into(),
            path: format!("/api/session/{session}/compact"),
            reply: Reply {
                body: Some(json!({"data": {"id": compact, "type": "compaction"}})),
                ..Default::default()
            },
            bind: [(compact.to_owned(), "/id".to_owned())]
                .into_iter()
                .collect(),
        });
        let end = if n == 0 {
            failed(
                compact,
                json!({"type": "provider.invalid-request",
                "message": "Upstream request failed: Model is unavailable.",
                "status": 400,
                "response": {"body": "{\"error\":{\"type\":\"server_error\",\"message\":\"Upstream request failed: Model is unavailable.\"}}"}}),
            )
        } else {
            failed(
                compact,
                json!({"type": "aborted", "message": "Compaction cancelled"}),
            )
        };
        script.steps.push(Step::Emit { events: end });
        script.steps.push(Step::Emit {
            events: vec![finish(&session)],
        });
    }
    // Отказ сжатия без ответа сервера: ход висит, закрывается силой.
    let recorded = "msg_clone002".to_owned();
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{session}/prompt"),
        reply: Reply {
            body: Some(json!({"data": {"id": recorded}})),
            ..Default::default()
        },
        bind: [(recorded.clone(), "/id".to_owned())].into_iter().collect(),
    });
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.inbox.enqueued",
                "data": {"inboxID": recorded, "sessionID": session}}),
            json!({"type": "session.inbox.delivered",
                "data": {"inboxID": recorded, "sessionID": session}}),
            json!({"type": "session.execution.started",
                "data": {"sessionID": session}}),
        ],
    });
    script
}

#[tokio::test]
async fn manual_compactions_report_their_outcome() {
    let mut bench = Bench::new(compaction_script());
    bench.start_ok().await;

    // Отказ сжатия закрывает период как успешный, текст провайдера показывает сжатие.
    let input = bench.input("x");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    assert_eq!(
        bench.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let mut events = bench
        .until(|event| matches!(event, AdapterEvent::Compacted { .. }))
        .await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    events.extend(bench.until_finished(input.command_id).await);
    assert_eq!(
        text_of(&events, "Error"),
        [
            "Ошибка OpenCode (provider.invalid-request): Upstream request failed: Model is unavailable."
        ]
    );

    // Прерывание даёт отказ aborted: блока нет, карточка сообщает итог.
    let input = bench.input("x");
    bench.accepted(&input).await;
    bench.until_finished(input.command_id).await;
    assert_eq!(
        bench.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    let mut events = bench
        .until(|event| matches!(event, AdapterEvent::Compacted { .. }))
        .await;
    assert!(matches!(
        events.last(),
        Some(AdapterEvent::Compacted { ok: false })
    ));
    events.extend(bench.until_finished(input.command_id).await);
    assert!(text_of(&events, "Error").is_empty());

    // Сервер отказал в сжатии: сообщается сразу.
    assert_eq!(bench.compact(Uuid::now_v7()).await, CompactOutcome::Failed);

    // Сжатие отклоняется, пока ход идёт.
    let input = bench.input("hang");
    bench.accepted(&input).await;
    assert_eq!(
        bench.compact(Uuid::now_v7()).await,
        CompactOutcome::NotApplicable
    );
    bench.close(CloseMode::Force).await;
}

// Зависший `opencode` не держит старт воркера: сопровождения Claude и Codex ждут за ним.
#[tokio::test]
async fn hung_server_does_not_hold_the_worker_past_the_deadline() {
    let mut script = ready();
    script.ready.silent = true;
    let fake = Fake::new(script);
    let data = fake.dir.path().join("worker");
    let cfg = OpenCodeConfig {
        executable: fake.exe.clone(),
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let found = discover_within(&cfg, &data, Duration::from_millis(300)).await;
    assert!(matches!(found, Err(DiscoverError::Timeout)));
    assert!(started.elapsed() < Duration::from_secs(5));
    fake.wait_gone().await;
}

// Правила потомкам уходят разом: зависший ответ одного не умножается на их число.
#[tokio::test]
async fn children_get_their_rules_at_once() {
    let capture = two_turns();
    let session = session_of(&capture);
    let mut script = with_rules_route(capture, vec![reply_204()]);
    let children: Vec<String> = (0..3).map(|n| format!("ses_child{n}")).collect();
    // Каждый ответ потомку ждёт остальных: последовательная рассылка встала бы на первом,
    // а разом все три проходят. Замер времени под нагрузкой гейта превышал секунду.
    let slow = Reply {
        status: 204,
        gather: Some(Gather {
            key: "children".into(),
            count: 3,
        }),
        ..Default::default()
    };
    for child in &children {
        script.set_route(
            "PATCH",
            &format!("/api/session/{child}"),
            vec![slow.clone()],
        );
    }
    let created = script
        .steps
        .iter()
        .position(|step| matches!(step, Step::Emit { .. }))
        .unwrap();
    script.steps.insert(
        created,
        Step::Emit {
            events: children
                .iter()
                .map(|child| {
                    json!({"type": "session.created",
                        "data": {"sessionID": child, "parentID": session}})
                })
                .collect(),
        },
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let first = bench.input("раз");
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;
    let mut second = bench.input("два");
    second.settings = Some(mode_change("read_only"));
    bench.accepted(&second).await;
    let patched = bench
        .fake
        .requests()
        .iter()
        .filter(|request| request["method"] == "PATCH")
        .count();
    assert_eq!(patched, 4, "the session and every child");
    bench.close(CloseMode::Graceful).await;
}

// Настоящая запись `live/compaction.jsonl`: прерывание даёт отказ `aborted`, затем терминал.
// Это решение владельца, а не ошибка: блока нет, карточка сообщает итог.

#[tokio::test]
async fn steer_during_a_turn_posts_steer_delivery_and_is_accepted() {
    // Вливание в идущий период: второй POST на `/prompt` с `delivery: "steer"`,
    // приём — тот же 200 с нашим id. Шаг при этом прерывается (живой прогон),
    // так что подпись в PWA предупреждает об этом.
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    let path = script.steps[position].expected_path().unwrap().to_owned();
    // Ответ-приём со своим плейсхолдером: bind подставит id запроса, иначе
    // ответ унаследовал бы id первого хода из таблицы подстановок.
    script.steps.insert(
        position + 1,
        Step::Expect {
            method: "POST".into(),
            path,
            reply: Reply {
                status: 200,
                body: Some(json!({"data": {"id": "msg_steer_bind"}})),
                ..Default::default()
            },
            bind: [("msg_steer_bind".to_owned(), "/id".to_owned())]
                .into_iter()
                .collect(),
        },
    );
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let first = bench.input("one");
    bench.accepted(&first).await;
    let second = bench.input("send now");
    let outcome = tokio::time::timeout(WAIT, bench.adapter.steer(&second))
        .await
        .expect("steer must finish");
    assert!(
        matches!(
            outcome,
            SteerOutcome::Accepted(ref proof) if proof.command_id == second.command_id
        ),
        "steer proof: {outcome:?}"
    );
    let requests = bench.fake.requests();
    let prompts: Vec<_> = requests
        .iter()
        .filter(|request| path_of(request).ends_with("/prompt"))
        .collect();
    assert_eq!(prompts.len(), 2, "normal prompt plus the steer");
    assert_eq!(prompts[0]["body"]["delivery"], "queue");
    assert_eq!(prompts[1]["body"]["delivery"], "steer");
    assert_eq!(
        prompts[1]["body"]["id"],
        format!("msg_{}", second.command_id.simple())
    );
    bench.close(CloseMode::Graceful).await;
}

/// Неуверенное вливание сверяется отдельно от обычного ввода: провал сверки
/// не трогает чужой ход — ни `delivery.active`, ни его конец.
#[tokio::test]
async fn failed_steer_reconciliation_leaves_the_running_turn_alone() {
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    let path = script.steps[position].expected_path().unwrap().to_owned();
    script.steps.insert(
        position + 1,
        Step::Expect {
            method: "POST".into(),
            path,
            reply: Reply {
                status: 500,
                body: Some(json!({"_tag": "UnknownError"})),
                ..Default::default()
            },
            bind: Default::default(),
        },
    );
    // После вливания проекций нет: сверка ничего не найдёт.
    script.steps.truncate(position + 2);
    let mut bench = Bench::new(script);
    bench.start_ok().await;
    let first = bench.input("one");
    bench.accepted(&first).await;
    let second = bench.input("send now");
    let outcome = tokio::time::timeout(WAIT, bench.adapter.steer(&second))
        .await
        .expect("steer must finish");
    assert!(
        matches!(outcome, SteerOutcome::Undetermined),
        "failed POST reconciles later: {outcome:?}"
    );
    // Гоняем события, пока сверка не уляжется: конца чужого хода быть не должно.
    // Сверка идёт опросами проекций (четыре круга): ждём их конец и тишину после,
    // а не фиксированный срок.
    let mut stray_finish = false;
    let mut quiet_since = None;
    let cap = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if std::time::Instant::now() >= cap {
            break;
        }
        if let Ok(event) =
            tokio::time::timeout(Duration::from_millis(200), bench.adapter.next_event()).await
        {
            if matches!(
                &event,
                AdapterEvent::RunFinished { input_command_id, .. }
                    if *input_command_id == second.command_id
            ) {
                stray_finish = true;
                break;
            }
            if matches!(
                &event,
                AdapterEvent::RunFinished { input_command_id, .. }
                    if *input_command_id == first.command_id
            ) {
                break;
            }
        }
        let reads = bench
            .fake
            .requests()
            .iter()
            .filter(|request| {
                request["method"] == "GET"
                    && (path_of(request).ends_with("/inbox")
                        || path_of(request).contains("/message/"))
            })
            .count();
        if reads >= 8 {
            let quiet = *quiet_since.get_or_insert(std::time::Instant::now());
            if quiet.elapsed() >= Duration::from_millis(500) {
                break;
            }
        } else {
            quiet_since = None;
        }
    }
    assert!(!stray_finish, "uncertain steer must not finish any turn");
    let requests = bench.fake.requests();
    // Двойник отдаёт пустую очередь на любую сессию: только путь живой сессии доказывает сверку.
    let inbox = format!("/api/session/{}/inbox", bench.fake.session());
    assert!(
        find_exact(&requests, "GET", &inbox).is_some(),
        "the steer was reconciled through projections: {requests:?}"
    );
    // Исходный ход жив: новый ввод отклоняется занятостью.
    assert!(
        matches!(
            bench.transmit(&bench.input("third")).await,
            TransmitOutcome::Rejected(reason) if reason == "turn_active"
        ),
        "the original turn must still run"
    );
    bench.close(CloseMode::Force).await;
}

/// Два неуверенных вливания в один ход сверяются независимо: ответы потеряны,
/// первое подтверждает очередь проекций, второе — событие очереди сервера.
#[tokio::test]
async fn two_uncertain_steers_are_both_confirmed_and_leave_the_turn_alone() {
    let mut script = ready();
    let position = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    let path = script.steps[position].expected_path().unwrap().to_owned();
    for (offset, placeholder) in ["msg_steer_first", "msg_steer_second"]
        .into_iter()
        .enumerate()
    {
        script.steps.insert(
            position + 1 + offset,
            Step::Expect {
                method: "POST".into(),
                path: path.clone(),
                reply: Reply {
                    status: 500,
                    body: Some(json!({"_tag": "UnknownError"})),
                    ..Default::default()
                },
                bind: [(placeholder.to_owned(), "/id".to_owned())]
                    .into_iter()
                    .collect(),
            },
        );
    }
    script.steps.insert(
        position + 3,
        Step::Emit {
            events: vec![json!({
                "type": "session.inbox.enqueued",
                "data": {"inboxID": "msg_steer_second"},
            })],
        },
    );
    // Исходный ход не завершается: проверяем, что вливания его не трогают.
    script.steps.truncate(position + 4);
    let mut bench = Bench::new(script);
    let started = bench.start_ok().await;
    let first = bench.input("one");
    bench.accepted(&first).await;
    let second = bench.input("send now one");
    let third = bench.input("send now two");
    // Только первое вливание видно в проекции очереди; второе подтверждает событие.
    bench.fake.write_override(
        "GET",
        &format!("/api/session/{}/inbox", started.native_conversation_id),
        &json!({"data": [{"id": format!("msg_{}", second.command_id.simple())}]}),
    );
    for input in [&second, &third] {
        let outcome = tokio::time::timeout(WAIT, bench.adapter.steer(input))
            .await
            .expect("steer must finish");
        assert!(
            matches!(outcome, SteerOutcome::Undetermined),
            "lost response reconciles later: {outcome:?}"
        );
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    let mut confirmed = Vec::new();
    while confirmed.len() < 2 && std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let Ok(event) = tokio::time::timeout(remaining, bench.adapter.next_event()).await else {
            break;
        };
        if let AdapterEvent::InputAccepted { command_id } = event {
            confirmed.push(command_id);
        }
        assert!(
            !matches!(
                &event,
                AdapterEvent::RunFinished { input_command_id, .. }
                    if *input_command_id == second.command_id
                        || *input_command_id == third.command_id
            ),
            "an uncertain steer must not finish a turn"
        );
    }
    confirmed.sort();
    let mut expected = vec![second.command_id, third.command_id];
    expected.sort();
    assert_eq!(confirmed, expected, "both steers were reconciled");
    // Исходный ход жив: новый ввод отклоняется занятостью.
    assert!(
        matches!(
            bench.transmit(&bench.input("fourth")).await,
            TransmitOutcome::Rejected(reason) if reason == "turn_active"
        ),
        "the original turn must still run"
    );
    bench.close(CloseMode::Force).await;
}

#[tokio::test]
async fn steer_without_a_turn_sends_nothing() {
    let mut bench = Bench::new(ready());
    bench.start_ok().await;
    let input = bench.input("nowhere");
    let outcome = tokio::time::timeout(WAIT, bench.adapter.steer(&input))
        .await
        .expect("steer must finish");
    assert!(
        matches!(&outcome, SteerOutcome::NotApplicable(reason) if reason == "no_turn"),
        "{outcome:?}"
    );
    let requests = bench.fake.requests();
    assert!(
        !requests
            .iter()
            .any(|request| path_of(request).ends_with("/prompt")),
        "no prompt without a running turn"
    );
    bench.close(CloseMode::Graceful).await;
}

fn fork_script(parent: &str, forked: &str, resumed: Option<bool>) -> Script {
    let mut script = ready();
    script.steps.clear();
    let found = Reply {
        body: Some(json!({"data": {
            "id": forked,
            "title": "canterlot",
            "permissions": PermissionMode::ReadOnly.session_rules_side(),
        }})),
        ..Default::default()
    };
    let path = format!("/api/session/{forked}");
    let replies = match resumed {
        Some(true) => vec![found.clone(), found],
        Some(false) | None => vec![found],
    };
    script.set_route("GET", &path, replies);
    script.set_route(
        "POST",
        &format!("/api/session/{parent}/fork"),
        vec![Reply {
            body: Some(json!({"data": {"id": forked, "title": "p (fork #1)"}})),
            ..Default::default()
        }],
    );
    for (method, path) in [
        ("PATCH", format!("/api/session/{forked}")),
        ("POST", format!("/api/session/{forked}/model")),
    ] {
        script.set_route(method, &path, vec![reply_204()]);
    }
    script
}

fn side_effect(permissions: &Value, tool: &str) -> Option<String> {
    permissions
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|rule| rule["action"] == tool || rule["action"] == "*")
        .and_then(|rule| rule["effect"].as_str())
        .map(str::to_owned)
}

#[tokio::test]
async fn fork_creates_a_fresh_session_and_sets_side_rules_and_model() {
    let parent = "ses_11112222333344445555666677778888";
    let forked = "ses_99990000111122223333444455556666";
    let mut bench = Bench::new(fork_script(parent, forked, None));
    bench.spec.native_conversation_id = None;
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    let started = bench.start_ok().await;
    assert!(started.fresh_fork);
    // Отчитывается своим нативным id, а не родительским.
    assert_eq!(started.native_conversation_id, forked);
    let requests = bench.fake.requests();
    let fork = find_exact(&requests, "POST", &format!("/api/session/{parent}/fork")).unwrap();
    assert_eq!(fork["body"], json!({}));
    // Родительская запись не тронута семантически: кроме самого форка ни один
    // запрос не читает, не правит и не продолжает родительский id.
    assert!(
        requests.iter().all(|request| {
            let path = path_of(request);
            !path.contains(parent) || path.ends_with("/fork")
        }),
        "{requests:?}"
    );
    // Ни создания, ни resume: только форк.
    assert!(find(&requests, "POST", "/api/session").is_none());
    assert!(find_exact(&requests, "GET", &format!("/api/session/{parent}")).is_none());
    // Перед первым вводом — права read-only без подагентов и предназначенная модель.
    let patch = find_exact(&requests, "PATCH", &format!("/api/session/{forked}")).unwrap();
    let permissions = &patch["body"]["permissions"];
    assert_eq!(side_effect(permissions, "*").as_deref(), Some("deny"));
    assert_eq!(
        side_effect(permissions, "subagent").as_deref(),
        Some("deny")
    );
    assert_eq!(side_effect(permissions, "task").as_deref(), Some("deny"));
    assert_eq!(
        side_effect(permissions, "todowrite").as_deref(),
        Some("allow")
    );
    assert_eq!(side_effect(permissions, "read").as_deref(), Some("allow"));
    let model = find(&requests, "POST", "/model").unwrap();
    assert_eq!(
        model["body"]["model"],
        json!({"id": "fake-1", "providerID": "fake", "variant": "high"})
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn side_start_resumes_the_live_session_without_forking() {
    let parent = "ses_11112222333344445555666677778888";
    let forked = "ses_99990000111122223333444455556666";
    let mut bench = Bench::new(fork_script(parent, forked, Some(true)));
    bench.spec.native_conversation_id = Some(forked.into());
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    let started = bench.start_ok().await;
    assert!(!started.fresh_fork);
    assert_eq!(started.native_conversation_id, forked);
    let requests = bench.fake.requests();
    assert!(find(&requests, "POST", "/fork").is_none());
    bench.close(CloseMode::Graceful).await;
}

/// Неподдержанную границу ветки отвергаем до запуска сервера и любых побочных действий,
/// а не подменяем её полной копией истории.
async fn assert_opencode_cut_is_rejected(cut: Option<String>, resumed: bool, side_mcp: bool) {
    let parent = "ses_11112222333344445555666677778888";
    let child = "ses_99990000111122223333444455556666";
    let mut bench = Bench::new(fork_script(parent, child, resumed.then_some(true)));
    bench.spec.native_conversation_id = resumed.then(|| child.to_owned());
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut,
        side_mcp,
    });
    let error = bench
        .start()
        .await
        .expect_err("a branch cut must be rejected");
    assert!(matches!(error, AdapterError::ForkFailed), "{error:?}");
    assert!(
        bench.fake.entries().is_empty(),
        "CLI must not boot: {:?}",
        bench.fake.entries()
    );
    assert!(
        bench.fake.requests().is_empty(),
        "no fork, full copy or session request may be sent"
    );
    assert_eq!(
        std::fs::read_dir(&bench.exec_dir).unwrap().count(),
        0,
        "adapter wrote execution files before rejecting the cut"
    );
}

#[tokio::test]
async fn fresh_opencode_fork_with_any_cut_is_rejected_before_effects() {
    for cut in [Some("parent-turn".to_owned()), Some(String::new())] {
        for side_mcp in [false, true] {
            assert_opencode_cut_is_rejected(cut.clone(), false, side_mcp).await;
        }
    }
}

#[tokio::test]
async fn resumed_opencode_fork_with_any_cut_is_rejected_before_effects() {
    for cut in [Some("parent-turn".to_owned()), Some(String::new())] {
        for side_mcp in [false, true] {
            assert_opencode_cut_is_rejected(cut.clone(), true, side_mcp).await;
        }
    }
}

#[tokio::test]
async fn side_start_reforks_when_the_side_session_is_gone() {
    let parent = "ses_11112222333344445555666677778888";
    let forked = "ses_99990000111122223333444455556666";
    let native = "ses_deaddeaddeaddeaddeaddeaddeaddead";
    let mut script = fork_script(parent, forked, Some(false));
    script.set_route(
        "GET",
        &format!("/api/session/{native}"),
        vec![Reply {
            status: 404,
            body: Some(json!({"_tag": "SessionNotFoundError", "sessionID": native})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(native.into());
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    // Непустой унаследованный хвост нового форка: сервер отдаёт его в desc-порядке,
    // а чтение хвоста разворачивает в хронологию. Перефорк обязан только молча
    // отметить родительский текст и инструмент виденными: блоками до первого
    // ввода они выходить не должны.
    let mut inherited = fork_snapshot();
    inherited["data"][1]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "type": "tool", "id": "call_fork_inherited", "name": "read",
            "state": {"status": "completed", "input": {"path": "notes.txt"},
                "content": [{"type": "text", "text": "содержимое родителя"}],
                "metadata": {"truncated": false}},
            "time": {"created": 1793423557200_i64, "ran": 1793423557210_i64,
                "completed": 1793423557250_i64},
        }));
    bench
        .fake
        .set_override("GET", &format!("/api/session/{forked}/message"), &inherited);
    let started = bench.start_ok().await;
    assert!(started.fresh_fork);
    assert_eq!(started.native_conversation_id, forked);
    let mut events = Vec::new();
    while let Ok(event) =
        tokio::time::timeout(Duration::from_millis(300), bench.adapter.next_event()).await
    {
        events.push(event);
    }
    assert!(
        ledger(&events).is_empty(),
        "inherited tail emitted as fresh blocks: {events:?}"
    );
    assert_eq!(prompts(&bench), 0, "no prompt is sent on a re-fork start");
    assert_eq!(
        fork_message_reads(&bench),
        1,
        "the inherited tail is read once to seed the fork"
    );
    let requests = bench.fake.requests();
    let forks: Vec<&Value> = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/fork"))
        .collect();
    assert_eq!(forks.len(), 1, "exactly one re-fork: {requests:?}");
    assert!(
        requests.iter().all(|request| {
            let path = path_of(request);
            !path.contains(parent) || path.ends_with("/fork")
        }),
        "parent untouched apart from the fork: {requests:?}"
    );
    // Политика нового форка применена и прочитана обратно до старта.
    let patch = find_exact(&requests, "PATCH", &format!("/api/session/{forked}")).unwrap();
    let permissions = &patch["body"]["permissions"];
    assert_eq!(side_effect(permissions, "*").as_deref(), Some("deny"));
    assert_eq!(
        side_effect(permissions, "subagent").as_deref(),
        Some("deny")
    );
    assert_eq!(side_effect(permissions, "task").as_deref(), Some("deny"));
    assert_eq!(side_effect(permissions, "read").as_deref(), Some("allow"));
    let model = find(&requests, "POST", "/model").unwrap();
    assert_eq!(
        model["body"]["model"],
        json!({"id": "fake-1", "providerID": "fake", "variant": "high"})
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "GET"
                && path_of(request) == format!("/api/session/{forked}"))
            .count(),
        1,
        "policy readback of the new fork: {requests:?}"
    );
    bench.close(CloseMode::Graceful).await;
}

const FORK_PARENT: &str = "ses_11112222333344445555666677778888";
const FORKED: &str = "ses_99990000111122223333444455556666";
const FORK_PARENT_USER: &str = "msg_fork_parent_user";
const FORK_INHERITED_ASST: &str = "msg_fork_inherited_asst";
const FORK_INHERITED_IDLE: &str = "msg_fork_inherited_idle";
const FORK_NEW_ASST: &str = "msg_fork_new_asst";
const FORK_NEW_IDLE: &str = "msg_fork_new_idle";

fn fork_user(id: &str, text: &str, created: i64) -> Value {
    json!({"id": id, "time": {"created": created}, "text": text, "type": "user"})
}

fn fork_idle(id: &str, created: i64) -> Value {
    json!({"id": id, "time": {"created": created},
        "type": "idle", "outcome": "succeeded"})
}

fn fork_assistant_done(
    id: &str,
    text: &str,
    input: u64,
    output: u64,
    cost: f64,
    created: i64,
    completed: i64,
) -> Value {
    json!({
        "id": id,
        "time": {"created": created, "streamed": completed - 100, "completed": completed},
        "type": "assistant", "agent": "build",
        "model": {"id": "fake-1", "providerID": "fake", "variant": "default"},
        "content": [{"type": "text", "text": text}],
        "finish": "stop", "cost": cost,
        "tokens": {"input": input, "output": output, "reasoning": 0,
            "cache": {"read": 0, "write": 0}},
    })
}

// Хвост форка в момент форка, порядок desc: родительский ход уже закрыт idle.
fn fork_snapshot() -> Value {
    json!({"data": [
        fork_idle(FORK_INHERITED_IDLE, 1793423557400_i64),
        fork_assistant_done(FORK_INHERITED_ASST, "ответ родителя", 111, 11, 0.001,
            1793423557100_i64, 1793423557300_i64),
        fork_user(FORK_PARENT_USER, "родительский ввод", 1793423557000_i64),
    ]})
}

fn fork_bench(script: Script) -> Bench {
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = None;
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: FORK_PARENT.into(),
        cut: None,
        side_mcp: true,
    });
    bench
}

fn fork_prompt_step(recorded: &str) -> Step {
    Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{FORKED}/prompt"),
        reply: live_reply(recorded),
        bind: [(recorded.to_owned(), "/id".to_owned())]
            .into_iter()
            .collect(),
    }
}

fn fork_message_reads(bench: &Bench) -> usize {
    bench
        .fake
        .requests()
        .iter()
        .filter(|request| request["method"] == "GET" && path_of(request).ends_with("/message"))
        .count()
}

// Первый ход свежего форка, разрыв посреди хода: сверка читает активный снимок, где
// нового idle ещё нет, поэтому хвост достигает последнего хода родителя. Расход и
// текст родителя — не этот ход: в итоге только новый шаг и новый текст.
#[tokio::test]
async fn fresh_fork_mid_turn_reconnect_does_not_count_the_inherited_turn() {
    let recorded = "msg_fork_new_user";
    let mut script = fork_script(FORK_PARENT, FORKED, None);
    script.steps.push(fork_prompt_step(recorded));
    let model = json!({"id": "fake-1", "providerID": "fake", "variant": "default"});
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.inbox.enqueued",
                "data": {"inboxID": recorded, "sessionID": FORKED}}),
            json!({"type": "session.inbox.delivered",
                "data": {"inboxID": recorded, "sessionID": FORKED}}),
            json!({"type": "session.execution.started",
                "data": {"sessionID": FORKED}}),
            json!({"type": "session.step.started",
                "data": {"sessionID": FORKED, "agent": "build", "model": model.clone(),
                    "assistantMessageID": FORK_NEW_ASST}}),
            json!({"type": "session.text.started",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0}}),
            json!({"type": "session.text.delta",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0, "delta": "ответ"}}),
        ],
    });
    script.steps.push(Step::DropSse);
    script.steps.push(Step::AwaitSubscription { count: 2 });
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.text.ended",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0, "text": "ответ новый"}}),
            json!({"type": "session.step.ended",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "finish": "stop", "cost": 0.002,
                    "tokens": {"input": 50, "output": 10, "reasoning": 0,
                        "cache": {"read": 0, "write": 0}}}}),
            json!({"type": "session.execution.succeeded",
                "data": {"sessionID": FORKED}}),
        ],
    });
    let mut active_data = json!({});
    active_data[FORKED] = json!({"type": "running"});
    script.set_route(
        "GET",
        "/api/session/active",
        vec![Reply {
            body: Some(json!({"data": active_data})),
            ..Default::default()
        }],
    );
    let mut bench = fork_bench(script);
    let message_path = format!("/api/session/{FORKED}/message");
    bench
        .fake
        .set_override("GET", &message_path, &fork_snapshot());
    let started = bench.start_ok().await;
    assert!(started.fresh_fork);
    let input = bench.input("дальше");
    let live_id = format!("msg_{}", input.command_id.simple());
    // Активный снимок после разрыва, desc: текущий шаг идёт (пустой текст, без
    // completed), дальше новый ввод, inherited idle и родительский ход.
    bench.fake.set_override(
        "GET",
        &message_path,
        &json!({"data": [
            {"id": FORK_NEW_ASST, "time": {"created": 1793423558750_i64},
                "type": "assistant", "agent": "build", "model": model.clone(),
                "content": [{"type": "text", "text": ""}]},
            fork_user(&live_id, "дальше", 1793423558700_i64),
            fork_idle(FORK_INHERITED_IDLE, 1793423557400_i64),
            fork_assistant_done(FORK_INHERITED_ASST, "ответ родителя", 111, 11, 0.001,
                1793423557100_i64, 1793423557300_i64),
            fork_user(FORK_PARENT_USER, "родительский ввод", 1793423557000_i64),
        ]}),
    );
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(usage_of(&events), (50, 10), "only the new step counts");
    assert_eq!(
        assert_each_block_once(&events),
        ["ответ новый"],
        "inherited text is not re-emitted"
    );
    assert_eq!(prompts(&bench), 1, "no prompt is sent twice");
    assert_eq!(subscriptions(&bench), 2);
    assert_eq!(
        fork_message_reads(&bench),
        2,
        "fork tail read + resync read"
    );
    bench.close(CloseMode::Graceful).await;
}

// Контроль: тот же разрыв, но ход целиком в разрыве. Терминальный снимок в
// хронологическом порядке desc: второй idle отсекает родителя уже в хвосте.
#[tokio::test]
async fn fresh_fork_terminal_snapshot_control_counts_only_the_new_turn() {
    let recorded = "msg_fork_new_user";
    let mut script = fork_script(FORK_PARENT, FORKED, None);
    script.steps.push(fork_prompt_step(recorded));
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.inbox.enqueued",
                "data": {"inboxID": recorded, "sessionID": FORKED}}),
            json!({"type": "session.inbox.delivered",
                "data": {"inboxID": recorded, "sessionID": FORKED}}),
            json!({"type": "session.execution.started",
                "data": {"sessionID": FORKED}}),
            json!({"type": "session.step.started",
                "data": {"sessionID": FORKED, "agent": "build",
                    "model": {"id": "fake-1", "providerID": "fake", "variant": "default"},
                    "assistantMessageID": FORK_NEW_ASST}}),
            json!({"type": "session.text.started",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0}}),
            json!({"type": "session.text.delta",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0, "delta": "ответ новый"}}),
        ],
    });
    script.steps.push(Step::DropSse);
    script.steps.push(Step::AwaitSubscription { count: 2 });
    script.set_route(
        "GET",
        "/api/session/active",
        vec![Reply {
            body: Some(json!({"data": {}})),
            ..Default::default()
        }],
    );
    let mut bench = fork_bench(script);
    let message_path = format!("/api/session/{FORKED}/message");
    bench
        .fake
        .set_override("GET", &message_path, &fork_snapshot());
    let started = bench.start_ok().await;
    assert!(started.fresh_fork);
    let input = bench.input("дальше");
    let live_id = format!("msg_{}", input.command_id.simple());
    bench.fake.set_override(
        "GET",
        &message_path,
        &json!({"data": [
            fork_idle(FORK_NEW_IDLE, 1793423559500_i64),
            fork_assistant_done(FORK_NEW_ASST, "ответ новый", 50, 10, 0.002,
                1793423558750_i64, 1793423559463_i64),
            fork_user(&live_id, "дальше", 1793423558700_i64),
            fork_idle(FORK_INHERITED_IDLE, 1793423557400_i64),
            fork_assistant_done(FORK_INHERITED_ASST, "ответ родителя", 111, 11, 0.001,
                1793423557100_i64, 1793423557300_i64),
            fork_user(FORK_PARENT_USER, "родительский ввод", 1793423557000_i64),
        ]}),
    );
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(usage_of(&events), (50, 10), "only the new step counts");
    assert_eq!(assert_each_block_once(&events), ["ответ новый"]);
    assert_eq!(prompts(&bench), 1, "no prompt is sent twice");
    assert_eq!(subscriptions(&bench), 2);
    bench.close(CloseMode::Graceful).await;
}

// Первый ввод ещё в очереди: разрыв до доставки. Снимок видит только хвост
// родителя и ввод в inbox; ход начнётся по живому потоку после сверки.
#[tokio::test]
async fn fresh_fork_input_still_in_inbox_reconnect_does_not_count_the_inherited_turn() {
    let recorded = "msg_fork_new_user";
    let mut script = fork_script(FORK_PARENT, FORKED, None);
    script.steps.push(fork_prompt_step(recorded));
    script.steps.push(Step::Emit {
        events: vec![json!({"type": "session.inbox.enqueued",
            "data": {"inboxID": recorded, "sessionID": FORKED}})],
    });
    script.steps.push(Step::AwaitSubscription { count: 2 });
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.inbox.delivered",
                "data": {"inboxID": recorded, "sessionID": FORKED}}),
            json!({"type": "session.execution.started",
                "data": {"sessionID": FORKED}}),
            json!({"type": "session.step.started",
                "data": {"sessionID": FORKED, "agent": "build",
                    "model": {"id": "fake-1", "providerID": "fake", "variant": "default"},
                    "assistantMessageID": FORK_NEW_ASST}}),
            json!({"type": "session.text.started",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0}}),
            json!({"type": "session.text.delta",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0, "delta": "ответ новый"}}),
            json!({"type": "session.text.ended",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "ordinal": 0, "text": "ответ новый"}}),
            json!({"type": "session.step.ended",
                "data": {"sessionID": FORKED, "assistantMessageID": FORK_NEW_ASST,
                    "finish": "stop", "cost": 0.002,
                    "tokens": {"input": 50, "output": 10, "reasoning": 0,
                        "cache": {"read": 0, "write": 0}}}}),
            json!({"type": "session.execution.succeeded",
                "data": {"sessionID": FORKED}}),
        ],
    });
    script.set_route(
        "GET",
        &format!("/api/session/{FORKED}/inbox"),
        vec![Reply {
            body: Some(json!({"data": [{"id": recorded}]})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/api/session/active",
        vec![Reply {
            body: Some(json!({"data": {}})),
            ..Default::default()
        }],
    );
    let mut bench = fork_bench(script);
    let message_path = format!("/api/session/{FORKED}/message");
    bench
        .fake
        .set_override("GET", &message_path, &fork_snapshot());
    let started = bench.start_ok().await;
    assert!(started.fresh_fork);
    let input = bench.input("дальше");
    bench.accepted(&input).await;
    bench.adapter.cut_stream();
    let events = bench.until_finished(input.command_id).await;
    assert_eq!(usage_of(&events), (50, 10), "only the new step counts");
    assert_eq!(
        assert_each_block_once(&events),
        ["ответ новый"],
        "inherited text is not re-emitted"
    );
    assert_eq!(prompts(&bench), 1, "no prompt is sent twice");
    assert_eq!(subscriptions(&bench), 2);
    assert_eq!(
        fork_message_reads(&bench),
        2,
        "fork tail read + resync read"
    );
    bench.close(CloseMode::Graceful).await;
}

/// Вход сменился после отказа хода на потере моделей: следующий ввод один раз
/// перезапускает процесс, чтобы взять свежие учётные данные. Без смены метки перезапуска нет.
#[tokio::test]
async fn a_sign_in_change_relaunches_the_process_once_before_the_next_turn() {
    let no_route = json!({
        "type": "provider.no-route",
        "message": "Model unavailable",
    });
    for changed in [true, false] {
        let mut bench = bench_with_turns(vec![
            (None, TurnEnd::Failed(no_route.clone())),
            (None, TurnEnd::Succeeded),
        ]);
        bench.start_ok().await;
        let first = bench.input("x");
        bench.accepted(&first).await;
        bench.until_finished(first.command_id).await;

        // Проба каталога попрошена сразу: по ней хаб ставит пометку, не дожидаясь периода.
        let stamp = bench
            .fake
            .dir
            .path()
            .join("data/opencode/credentials.changed");
        let reprobe = bench
            .fake
            .dir
            .path()
            .join("data/opencode/.opencode-reprobe");
        assert!(reprobe.exists(), "reprobe after a refused turn");
        if changed {
            std::fs::write(&stamp, "a new sign-in\n").unwrap();
        }

        let boots = bench
            .fake
            .entries()
            .iter()
            .filter(|entry| entry["boot"] == true)
            .count();
        let second = bench.input("y");
        // Исход второго хода зависит от сценария двойника; проверяется факт перезапуска.
        let _ = tokio::time::timeout(Duration::from_secs(10), bench.transmit(&second)).await;
        let after = bench
            .fake
            .entries()
            .iter()
            .filter(|entry| entry["boot"] == true)
            .count();
        if changed {
            assert!(
                after > boots,
                "a changed sign-in restarts the process: {boots} -> {after}"
            );
            // Один отказ — один перезапуск: повторный ввод не запускает ещё один.
            let third = bench.input("z");
            let _ = tokio::time::timeout(Duration::from_secs(5), bench.transmit(&third)).await;
            let again = bench
                .fake
                .entries()
                .iter()
                .filter(|entry| entry["boot"] == true)
                .count();
            assert_eq!(again, after, "the relaunch happens once");
        } else {
            assert_eq!(after, boots, "an unchanged sign-in does not restart");
        }
        bench.close(CloseMode::Graceful).await;
    }
}

// Ответ форка с родительским id нельзя применять: правило родителя осталось бы allow.
#[tokio::test]
async fn fork_refuses_the_parent_id_as_its_child_and_never_patches_the_parent() {
    let parent = "ses_11112222333344445555666677778888";
    let mut script = ready();
    script.steps.clear();
    script.set_route(
        "POST",
        &format!("/api/session/{parent}/fork"),
        vec![Reply {
            body: Some(json!({"data": {"id": parent}})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = None;
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    assert!(matches!(bench.start().await, Err(AdapterError::ForkFailed)));
    let requests = bench.fake.requests();
    assert!(
        find_exact(&requests, "PATCH", &format!("/api/session/{parent}")).is_none(),
        "{requests:?}"
    );
    assert!(
        find_exact(&requests, "POST", &format!("/api/session/{parent}/model")).is_none(),
        "{requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|request| path_of(request).ends_with("/prompt")),
        "{requests:?}"
    );
    bench.fake.wait_gone().await;
}

// 204 на PATCH не доказывает режим: перед первым вводом правила должны быть видны в сессии.
#[tokio::test]
async fn fork_fails_when_the_child_keeps_allow_rules_instead_of_read_only() {
    let parent = "ses_11112222333344445555666677778888";
    let forked = "ses_99990000111122223333444455556666";
    let mut script = fork_script(parent, forked, None);
    script.set_route(
        "GET",
        &format!("/api/session/{forked}"),
        vec![Reply {
            body: Some(json!({"data": {
                "id": forked,
                "permissions": [{"action": "*", "resource": "*", "effect": "allow"}],
            }})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = None;
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    assert!(matches!(bench.start().await, Err(AdapterError::ForkFailed)));
    let requests = bench.fake.requests();
    assert!(
        find_exact(&requests, "PATCH", &format!("/api/session/{parent}")).is_none(),
        "{requests:?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| path_of(request).ends_with("/fork"))
            .count(),
        1,
        "no duplicate fork after a failed policy check: {requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|request| path_of(request).ends_with("/prompt")),
        "{requests:?}"
    );
    bench.fake.wait_gone().await;
}

// Только 404 доказывает пропажу управляемой копии; прочие отказы перефорк не разрешают.
#[tokio::test]
async fn side_resume_refuses_to_refork_after_an_uncertain_lookup() {
    for (label, reply) in [
        (
            "auth",
            Reply {
                status: 401,
                body: Some(json!({"_tag": "UnauthorizedError"})),
                ..Default::default()
            },
        ),
        (
            "server",
            Reply {
                status: 500,
                body: Some(json!({"_tag": "UnknownError"})),
                ..Default::default()
            },
        ),
        (
            "bad body",
            Reply {
                body: Some(json!({"data": {}})),
                ..Default::default()
            },
        ),
    ] {
        let parent = "ses_11112222333344445555666677778888";
        let native = "ses_deaddeaddeaddeaddeaddeaddeaddead";
        let forked = "ses_99990000111122223333444455556666";
        let mut script = ready();
        script.steps.clear();
        script.set_route("GET", &format!("/api/session/{native}"), vec![reply]);
        script.set_route(
            "POST",
            &format!("/api/session/{parent}/fork"),
            vec![Reply {
                body: Some(json!({"data": {"id": forked}})),
                ..Default::default()
            }],
        );
        let mut bench = Bench::new(script);
        bench.spec.native_conversation_id = Some(native.into());
        bench.spec.permission_mode = "read_only".into();
        bench.spec.fork = Some(ForkSpec {
            parent_native_id: parent.into(),
            cut: None,
            side_mcp: true,
        });
        assert_eq!(bench.fail_reason().await, "resume_failed", "{label}");
        let requests = bench.fake.requests();
        assert!(
            find_exact(&requests, "POST", &format!("/api/session/{parent}/fork")).is_none(),
            "{label}: {requests:?}"
        );
        assert!(
            !requests
                .iter()
                .any(|request| path_of(request).ends_with("/prompt")),
            "{label}: {requests:?}"
        );
        bench.fake.wait_gone().await;
    }
}

// Сбой PATCH или модели после успешного чтения — тоже не повод заводить ещё одну копию.
#[tokio::test]
async fn side_resume_refuses_to_refork_after_a_failed_patch_or_model() {
    for (label, method, tail) in [("patch", "PATCH", ""), ("model", "POST", "/model")] {
        let parent = "ses_11112222333344445555666677778888";
        let native = "ses_22223333444455556666777788889999";
        let forked = "ses_99990000111122223333444455556666";
        let mut script = ready();
        script.steps.clear();
        script.set_route(
            "GET",
            &format!("/api/session/{native}"),
            vec![Reply {
                body: Some(json!({"data": {
                    "id": native,
                    "permissions": PermissionMode::ReadOnly.session_rules_side(),
                }})),
                ..Default::default()
            }],
        );
        script.set_route(
            method,
            &format!("/api/session/{native}{tail}"),
            vec![Reply {
                status: 500,
                body: Some(json!({"_tag": "UnknownError"})),
                ..Default::default()
            }],
        );
        script.set_route(
            "POST",
            &format!("/api/session/{parent}/fork"),
            vec![Reply {
                body: Some(json!({"data": {"id": forked}})),
                ..Default::default()
            }],
        );
        let mut bench = Bench::new(script);
        bench.spec.native_conversation_id = Some(native.into());
        bench.spec.permission_mode = "read_only".into();
        bench.spec.fork = Some(ForkSpec {
            parent_native_id: parent.into(),
            cut: None,
            side_mcp: true,
        });
        assert_eq!(bench.fail_reason().await, "resume_failed", "{label}");
        let requests = bench.fake.requests();
        assert!(
            find_exact(&requests, "POST", &format!("/api/session/{parent}/fork")).is_none(),
            "{label}: {requests:?}"
        );
        bench.fake.wait_gone().await;
    }
}

// Возобновлённая копия с allow-правилами не должна принять первый ввод в read_only.
#[tokio::test]
async fn side_resume_fails_before_input_when_the_child_policy_is_not_applied() {
    let parent = "ses_11112222333344445555666677778888";
    let native = "ses_22223333444455556666777788889999";
    let mut script = ready();
    script.steps.clear();
    script.set_route(
        "GET",
        &format!("/api/session/{native}"),
        vec![Reply {
            body: Some(json!({"data": {
                "id": native,
                "permissions": [{"action": "*", "resource": "*", "effect": "allow"}],
            }})),
            ..Default::default()
        }],
    );
    script.set_route(
        "PATCH",
        &format!("/api/session/{native}"),
        vec![reply_204()],
    );
    script.set_route(
        "POST",
        &format!("/api/session/{native}/model"),
        vec![reply_204()],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = Some(native.into());
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    assert_eq!(bench.fail_reason().await, "resume_failed");
    let requests = bench.fake.requests();
    assert!(
        find_exact(&requests, "POST", &format!("/api/session/{parent}/fork")).is_none(),
        "{requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|request| path_of(request).ends_with("/prompt")),
        "{requests:?}"
    );
    bench.fake.wait_gone().await;
}

// Возобновляемая запись не может быть родителем: иначе PATCH изменил бы живой источник.
#[tokio::test]
async fn side_resume_refuses_the_parent_as_the_stored_child_before_any_request() {
    let parent = "ses_11112222333344445555666677778888";
    let mut script = ready();
    script.steps.clear();
    let mut bench = Bench::new(script);
    // Инертный журнал родителя: уборка не должна дойти до него даже при пустом списке.
    let journal = bench
        .fake
        .dir
        .path()
        .join("data/opencode/shells")
        .join(format!("{parent}.json"));
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(&journal, "[]").unwrap();
    bench.spec.native_conversation_id = Some(parent.into());
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    assert_eq!(bench.fail_reason().await, "resume_failed");
    assert_eq!(
        std::fs::read_to_string(&journal).unwrap(),
        "[]",
        "the parent's orphan journal must stay untouched"
    );
    let requests = bench.fake.requests();
    let path = format!("/api/session/{parent}");
    assert!(
        find_exact(&requests, "GET", &path).is_none(),
        "{requests:?}"
    );
    assert!(
        find_exact(&requests, "PATCH", &path).is_none(),
        "{requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|request| path_of(request).ends_with("/fork")),
        "{requests:?}"
    );
    bench.fake.wait_gone().await;
}

// Битый родительский id не должен попасть в путь POST /fork.
#[tokio::test]
async fn fork_refuses_an_invalid_parent_before_the_post() {
    for parent in ["parent", "ses_bad/escape", "ses_"] {
        let mut script = ready();
        script.steps.clear();
        let mut bench = Bench::new(script);
        bench.spec.native_conversation_id = None;
        bench.spec.permission_mode = "read_only".into();
        bench.spec.fork = Some(ForkSpec {
            parent_native_id: parent.into(),
            cut: None,
            side_mcp: true,
        });
        assert!(matches!(bench.start().await, Err(AdapterError::ForkFailed)));
        let requests = bench.fake.requests();
        assert!(
            !requests.iter().any(|request| {
                path_of(request).contains("/api/session/") && path_of(request).ends_with("/fork")
            }),
            "{parent}: {requests:?}"
        );
        bench.fake.wait_gone().await;
    }
}

// Ответ форка без id — ошибка формы, а не повод править родителя или форкать ещё раз.
#[tokio::test]
async fn fork_fails_without_mutating_anything_when_the_child_id_is_missing() {
    let parent = "ses_11112222333344445555666677778888";
    let mut script = ready();
    script.steps.clear();
    script.set_route(
        "POST",
        &format!("/api/session/{parent}/fork"),
        vec![Reply {
            body: Some(json!({"data": {"title": "p (fork #1)"}})),
            ..Default::default()
        }],
    );
    let mut bench = Bench::new(script);
    bench.spec.native_conversation_id = None;
    bench.spec.permission_mode = "read_only".into();
    bench.spec.fork = Some(ForkSpec {
        parent_native_id: parent.into(),
        cut: None,
        side_mcp: true,
    });
    assert!(matches!(bench.start().await, Err(AdapterError::ForkFailed)));
    let requests = bench.fake.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| path_of(request).ends_with("/fork"))
            .count(),
        1,
        "{requests:?}"
    );
    assert!(
        !requests.iter().any(|request| {
            request["method"] == "PATCH" || path_of(request).ends_with("/model")
        }),
        "{requests:?}"
    );
    bench.fake.wait_gone().await;
}

mod native_receiver;
