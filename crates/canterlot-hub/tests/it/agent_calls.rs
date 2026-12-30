//! Тесты задачи 4 плана 2c: вызовы инструментов агента в хабе.
//!
//! Агент действует только на свою сессию: разговор и владелец выводятся
//! из живого исполнения и поколения на вызвавшей машине, а не из аргументов.

use std::time::Duration;

use canterlot_hub::{
    activity::{self, Thresholds},
    config::HubTimers,
    conversations,
    delivery::ContentBlock,
    executions::{self, StartedExecution},
    grpc::{AGENT_CALLS_PER_MACHINE, HubGrpc},
    installation, machines, presets,
    session::Registry,
    testkit,
};
use canterlot_proto::worker::v1::{AgentCallRequest, worker_data_server::WorkerData};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tonic::{Code, Request};
use uuid::Uuid;

struct Fx {
    pool: PgPool,
    grpc: HubGrpc,
    owner: Uuid,
    machine: Uuid,
    token: String,
    conversation: Uuid,
    execution: StartedExecution,
    _dir: tempfile::TempDir,
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        let dir = testkit::scratch_dir().unwrap();
        let installation = installation::init(&pool, &dir.path().join("manifest"))
            .await
            .unwrap();
        let owner = installation.owner_id;
        let machine = machines::add(&pool, owner, "synthetic").await.unwrap();
        testkit::seed_catalog(&pool, machine.machine_id).await;
        let conversation = testkit::seed_conversation(&pool, owner, machine.machine_id).await;
        sqlx::query("update conversations set model='synthetic-small',effort='high' where id=$1")
            .bind(conversation)
            .execute(&pool)
            .await
            .unwrap();
        let execution = executions::start(&pool, owner, conversation, Uuid::now_v7())
            .await
            .unwrap();
        let timers = HubTimers::default();
        let grpc = HubGrpc::new(
            pool.clone(),
            Registry::new(timers.clone()),
            installation,
            timers,
        );
        Self {
            pool,
            grpc,
            owner,
            machine: machine.machine_id,
            token: machine.token,
            conversation,
            execution,
            _dir: dir,
        }
    }

    fn request(
        &self,
        tool: &str,
        args: Value,
        call_id: &Uuid,
        execution: Option<(Uuid, i64)>,
        token: Option<&str>,
    ) -> Request<AgentCallRequest> {
        let (execution_id, generation) =
            execution.unwrap_or((self.execution.execution_id, self.execution.generation));
        let mut request = Request::new(AgentCallRequest {
            execution_id: execution_id.to_string(),
            generation: generation as u64,
            call_id: call_id.to_string(),
            tool: tool.to_owned(),
            arguments_json: args.to_string(),
        });
        let token = token.unwrap_or(&self.token);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    }

    async fn agent(
        &self,
        tool: &str,
        args: Value,
        call_id: &Uuid,
    ) -> canterlot_proto::worker::v1::AgentCallResponse {
        let result =
            WorkerData::agent_call(&self.grpc, self.request(tool, args, call_id, None, None)).await;
        assert!(result.is_ok(), "вызов агента должен отвечать: {result:?}");
        result.unwrap().into_inner()
    }

    async fn create_preset(&self, title: &str, text: &str) -> Value {
        presets::create(
            &self.pool,
            self.owner,
            &Uuid::now_v7().to_string(),
            presets::NewPreset {
                title: title.to_owned(),
                description: None,
                text: text.to_owned(),
                purpose: canterlot_hub::presets::PresetPurpose::Instructions,
            },
            presets::Actor::Owner,
            Uuid::now_v7(),
        )
        .await
        .map(|preset| serde_json::to_value(preset).unwrap())
        .unwrap()
    }
}

#[tokio::test]
async fn agent_call_requires_live_execution_on_the_calling_machine() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    // Неизвестное исполнение.
    let unknown = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "presets.list",
            json!({}),
            &Uuid::now_v7(),
            Some((Uuid::now_v7(), 1)),
            None,
        ),
    )
    .await;
    assert!(unknown.is_ok(), "неизвестное исполнение: {unknown:?}");
    assert_eq!(
        unknown.unwrap().into_inner().error_code,
        "execution_not_live"
    );
    // Устаревшее поколение.
    let stale = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "presets.list",
            json!({}),
            &Uuid::now_v7(),
            Some((fx.execution.execution_id, fx.execution.generation + 1)),
            None,
        ),
    )
    .await;
    assert!(stale.is_ok(), "устаревшее поколение: {stale:?}");
    assert_eq!(stale.unwrap().into_inner().error_code, "execution_not_live");
    // Исполнение другой машины.
    let other = machines::add(&fx.pool, fx.owner, "чужая").await.unwrap();
    let other_conversation = testkit::seed_conversation(&fx.pool, fx.owner, other.machine_id).await;
    let other_execution = executions::start(&fx.pool, fx.owner, other_conversation, Uuid::now_v7())
        .await
        .unwrap();
    let foreign = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "presets.list",
            json!({}),
            &Uuid::now_v7(),
            Some((other_execution.execution_id, other_execution.generation)),
            None,
        ),
    )
    .await;
    assert!(foreign.is_ok(), "исполнение другой машины: {foreign:?}");
    assert_eq!(
        foreign.unwrap().into_inner().error_code,
        "execution_not_live"
    );
    // Остановленное исполнение.
    executions::set_state(
        &fx.pool,
        fx.execution.execution_id,
        canterlot_hub::model::ExecutionState::Stopped,
        Some("start_cancelled"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let stopped = WorkerData::agent_call(
        &fx.grpc,
        fx.request("presets.list", json!({}), &Uuid::now_v7(), None, None),
    )
    .await;
    assert!(stopped.is_ok(), "остановленное исполнение: {stopped:?}");
    assert_eq!(
        stopped.unwrap().into_inner().error_code,
        "execution_not_live"
    );
}

#[tokio::test]
async fn list_returns_summaries_applied_and_pending_and_text_only_by_id() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let secret = format!("секретный-текст-пресета-{}", Uuid::now_v7());
    let created = fx.create_preset("Агентский список", &secret).await;
    let preset_id = created["id"].as_str().unwrap().to_owned();
    let response = fx.agent("presets.list", json!({}), &Uuid::now_v7()).await;
    assert_eq!(response.error_code, "");
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    let presets = body["presets"].as_array().unwrap();
    assert!(presets.len() >= 3, "встроенные и созданный: {body}");
    assert_eq!(presets[0]["id"], "clean");
    assert_eq!(presets[1]["id"], "owner");
    assert!(
        presets.iter().any(|preset| preset["id"] == preset_id),
        "{body}"
    );
    assert_eq!(body["applied"]["id"], "clean");
    assert!(body["pending"].is_null(), "{body}");
    assert!(body.get("preset").is_none(), "{body}");
    assert!(!response.result_json.contains(&secret), "текст не в списке");
    // Только по id агент читает текст.
    let response = fx
        .agent("presets.list", json!({"id": preset_id}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "");
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(body["preset"]["text"], secret);
}

#[tokio::test]
async fn save_creates_agent_origin_preset_and_updates_with_base_revision() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let call_id = Uuid::now_v7();
    let response = fx
        .agent(
            "presets.save",
            json!({"title": "Агентский пресет", "text": "текст агента"}),
            &call_id,
        )
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(body["revision"], 1);
    let mut conn = fx.pool.acquire().await.unwrap();
    let stored = presets::get(&mut conn, fx.owner, &presets::PresetRef::Custom(id))
        .await
        .unwrap();
    assert_eq!(stored.summary.created.by, "agent");
    assert_eq!(
        stored.summary.created.conversation_id,
        Some(fx.conversation)
    );
    // Правка с текущей базовой версией.
    let response = fx
        .agent(
            "presets.save",
            json!({"id": id.to_string(), "title": "Агентский пресет", "text": "текст агента v2", "base_revision": 1}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(body["revision"], 2);
    let stored = presets::get(&mut conn, fx.owner, &presets::PresetRef::Custom(id))
        .await
        .unwrap();
    assert_eq!(stored.summary.last_edit.as_ref().unwrap().by, "agent");
}

#[tokio::test]
async fn save_refuses_builtins_stale_revision_and_missing_base_revision() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    for builtin in ["clean", "owner"] {
        let response = fx
            .agent(
                "presets.save",
                json!({"id": builtin, "title": "Чужое", "text": "текст", "base_revision": 0}),
                &Uuid::now_v7(),
            )
            .await;
        assert_eq!(response.error_code, "preset_builtin", "{builtin}");
    }
    let created = fx
        .agent(
            "presets.save",
            json!({"title": "Агентский конфликт", "text": "текст v1"}),
            &Uuid::now_v7(),
        )
        .await;
    let created: Value = serde_json::from_str(&created.result_json).unwrap();
    let preset_id = created["id"].as_str().unwrap().to_owned();
    let revision = created["revision"].as_i64().unwrap();
    // Без base_revision правка запрещена.
    let response = fx
        .agent(
            "presets.save",
            json!({"id": preset_id, "title": "Агентский конфликт", "text": "текст v2"}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "invalid_arguments");
    // Устаревшая базовая версия.
    let response = fx
        .agent(
            "presets.save",
            json!({"id": preset_id, "title": "Агентский конфликт", "text": "текст v2", "base_revision": revision + 5}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "preset_revision_conflict");
    assert!(
        response.error_message.contains(&revision.to_string()),
        "текущая версия в сообщении: {}",
        response.error_message
    );
    // Неизвестный пресет.
    let response = fx
        .agent(
            "presets.save",
            json!({"id": Uuid::now_v7().to_string(), "title": "Нет", "text": "текст", "base_revision": 1}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "preset_not_found");
}

#[tokio::test]
async fn apply_sets_pending_on_own_conversation_only() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let created = fx
        .create_preset("Агентское применение", "текст применения")
        .await;
    let preset_id = created["id"].as_str().unwrap().to_owned();
    let response = fx
        .agent("presets.apply", json!({"id": preset_id}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(body["id"], preset_id);
    assert_eq!(body["applies"], "next_turn");
    let detail = conversations::detail(
        &mut fx.pool.acquire().await.unwrap(),
        fx.owner,
        fx.conversation,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        detail.settings.pending["instruction_profile"], preset_id,
        "подвешенная смена своей сессии"
    );
    // Вызов от имени другого исполнения меняет только его сессию.
    let other_conversation = testkit::seed_conversation(&fx.pool, fx.owner, fx.machine).await;
    sqlx::query("update conversations set model='synthetic-small',effort='high' where id=$1")
        .bind(other_conversation)
        .execute(&fx.pool)
        .await
        .unwrap();
    let other = executions::start(&fx.pool, fx.owner, other_conversation, Uuid::now_v7())
        .await
        .unwrap();
    let result = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "presets.apply",
            json!({"id": "clean"}),
            &Uuid::now_v7(),
            Some((other.execution_id, other.generation)),
            None,
        ),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(result.unwrap().into_inner().error_code, "");
    let mut conn = fx.pool.acquire().await.unwrap();
    let other_detail = conversations::detail(&mut conn, fx.owner, other_conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        other_detail.settings.pending["instruction_profile"],
        "clean"
    );
    let own_detail = conversations::detail(&mut conn, fx.owner, fx.conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        own_detail.settings.pending["instruction_profile"], preset_id,
        "чужая сессия не тронута"
    );
}

#[tokio::test]
async fn same_call_id_is_idempotent() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let call_id = Uuid::now_v7();
    let args = json!({"title": "Идемпотентный", "text": "текст"});
    let first = fx.agent("presets.save", args.clone(), &call_id).await;
    assert_eq!(first.error_code, "", "{}", first.error_message);
    let second = fx.agent("presets.save", args, &call_id).await;
    assert_eq!(second.error_code, "", "{}", second.error_message);
    assert_eq!(first.result_json, second.result_json, "повтор вернул ответ");
    // Тот же call_id с другим телом — конфликт, а не вторая запись.
    let conflict = fx
        .agent(
            "presets.save",
            json!({"title": "Другой заголовок", "text": "текст"}),
            &call_id,
        )
        .await;
    assert_eq!(conflict.error_code, "idempotency_conflict");
}

#[tokio::test]
async fn unknown_tool_and_bad_arguments_are_error_codes_not_status() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let response = fx.agent("presets.delete", json!({}), &Uuid::now_v7()).await;
    assert_eq!(response.error_code, "unknown_tool");
    // Не объект.
    let response = fx.agent("presets.list", json!([]), &Uuid::now_v7()).await;
    assert_eq!(response.error_code, "invalid_arguments");
    // Неизвестное поле.
    let response = fx
        .agent("presets.list", json!({"unknown": "поле"}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "invalid_arguments");
    // Неверный тип.
    let response = fx
        .agent(
            "presets.save",
            json!({"title": 42, "text": "текст"}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "invalid_arguments");
    // Тело больше лимита.
    let big = "я".repeat(canterlot_proto::limits::MAX_AGENT_CALL_BYTES + 1);
    let oversized = AgentCallRequest {
        execution_id: fx.execution.execution_id.to_string(),
        generation: fx.execution.generation as u64,
        call_id: Uuid::now_v7().to_string(),
        tool: "presets.list".to_owned(),
        arguments_json: big,
    };
    let mut raw = Request::new(oversized);
    raw.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", fx.token).parse().unwrap(),
    );
    let result = WorkerData::agent_call(&fx.grpc, raw).await;
    assert!(
        result.is_ok(),
        "переполнение — код, а не статус: {result:?}"
    );
    assert_eq!(result.unwrap().into_inner().error_code, "too_large");
}

use std::sync::{Mutex, OnceLock};

static BUFFER: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();
#[derive(Clone)]
struct Capture;
impl std::io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        BUFFER
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap()
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Capture {
        Capture
    }
}
fn capture_logs() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Capture)
        .try_init();
}

fn captured_logs() -> String {
    String::from_utf8(
        BUFFER
            .get()
            .expect("перехват журнала установлен")
            .lock()
            .unwrap()
            .clone(),
    )
    .unwrap()
}

#[tokio::test]
async fn agent_call_logs_contain_no_arguments() {
    let pool = canterlot_hub::testkit::db().await;
    capture_logs();
    let fx = Fx::new(pool).await;
    // Шестнадцатеричный UUID без дефисов: с дефисами он изредка проходит порог энтропии
    // сканера секретов, и пресет отклоняется как looks_like_secret.
    let marker = format!("СЕКРЕТ АРГУМЕНТОВ {}", Uuid::now_v7().simple());
    let call_id = Uuid::now_v7();
    let response = fx
        .agent(
            "presets.save",
            json!({"title": "Журнал без текста", "text": marker}),
            &call_id,
        )
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let list = fx.agent("presets.list", json!({}), &Uuid::now_v7()).await;
    assert_eq!(list.error_code, "");
    let logs = captured_logs();
    assert!(!logs.contains(&marker), "аргументы в журнале: {logs}");
    assert!(
        logs.contains(&call_id.to_string()),
        "идентификатор вызова в журнале: {logs}"
    );
}

#[tokio::test]
async fn session_tools_check_arguments_after_the_liveness_check() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    for tool in canterlot_hub::session_tools::TOOLS {
        // Не объект: проверка аргументов общая для всех инструментов.
        let response = fx.agent(tool, json!([]), &Uuid::now_v7()).await;
        assert_eq!(response.error_code, "invalid_arguments", "{tool}");
    }
    let stale = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "sessions.list",
            json!({}),
            &Uuid::now_v7(),
            Some((Uuid::now_v7(), 1)),
            None,
        ),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(stale.error_code, "execution_not_live");
}

#[tokio::test]
async fn tool_failure_logs_no_text() {
    let pool = canterlot_hub::testkit::db().await;
    capture_logs();
    let fx = Fx::new(pool).await;
    let marker = format!("СЕКРЕТ ТЕКСТА {}", Uuid::now_v7().simple());
    let cases = [
        (
            json!({"session_id": Uuid::now_v7(), "text": marker}),
            "session_not_found",
        ),
        (
            json!({"session_id": marker, "text": marker}),
            "invalid_arguments",
        ),
        (
            json!({"session_id": fx.conversation, "text": marker}),
            "session_not_found",
        ),
        (
            json!({"session_id": fx.conversation, "text": marker.repeat(2000)}),
            "text_too_large",
        ),
    ];
    let mut calls = Vec::new();
    for (arguments, expected) in cases {
        let call_id = Uuid::now_v7();
        let response = fx.agent("sessions.send", arguments, &call_id).await;
        assert_eq!(response.error_code, expected);
        assert!(!response.error_message.contains(&marker));
        calls.push(call_id);
    }
    let logs = captured_logs();
    assert!(!logs.contains(&marker), "text in the log: {logs}");
    for call_id in calls {
        assert!(logs.contains(&call_id.to_string()));
    }
}

#[tokio::test]
async fn argument_errors_name_the_field_and_never_echo_values() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    // Неизвестный аргумент: имя и список допустимых.
    let unknown = fx
        .agent(
            "sessions.spawn",
            json!({"brief": "x", "workdirr": "/tmp"}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(unknown.error_code, "invalid_arguments");
    assert!(
        unknown
            .error_message
            .contains("unknown argument 'workdirr'"),
        "{}",
        unknown.error_message
    );
    assert!(
        unknown.error_message.contains("its arguments are:"),
        "{}",
        unknown.error_message
    );
    assert!(
        unknown.error_message.contains("brief"),
        "{}",
        unknown.error_message
    );
    assert!(
        unknown.error_message.contains("Fix the argument"),
        "подсказка: {}",
        unknown.error_message
    );
    // Обязательный аргумент назван.
    let missing = fx.agent("sessions.spawn", json!({}), &Uuid::now_v7()).await;
    assert_eq!(missing.error_code, "invalid_arguments");
    assert!(
        missing
            .error_message
            .starts_with("session_spawn: missing required argument 'brief'"),
        "{}",
        missing.error_message
    );
    // Неверный тип: поле названо, значение не повторяется.
    let marker = format!("СЕКРЕТ {}", Uuid::now_v7().simple());
    let mistyped = fx
        .agent(
            "sessions.spawn",
            json!({"brief": marker, "isolated": marker}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(mistyped.error_code, "invalid_arguments");
    assert!(
        mistyped.error_message.contains("argument 'isolated'"),
        "{}",
        mistyped.error_message
    );
    assert!(
        !mistyped.error_message.contains(&marker),
        "значение в ошибке: {}",
        mistyped.error_message
    );
}

#[test]
fn every_tool_error_code_says_what_to_do_next() {
    use canterlot_hub::session_tools::{ToolError, ToolErrorCode};
    for code in ToolErrorCode::ALL {
        let hint = code.hint();
        assert!(!hint.trim().is_empty(), "{} без подсказки", code.as_str());
        assert!(
            hint.is_ascii() && hint.ends_with('.'),
            "{}: подсказка по-английски и с точкой: {hint}",
            code.as_str()
        );
        let text = ToolError::new(code).text();
        assert!(
            text.starts_with(code.default_message()) && text.ends_with(hint),
            "{}: {text}",
            code.as_str()
        );
    }
}

#[test]
fn session_tool_error_codes_are_unique_snake_case_with_messages() {
    use canterlot_hub::session_tools::ToolErrorCode;
    let mut seen = std::collections::BTreeSet::new();
    for code in ToolErrorCode::ALL {
        let wire = code.as_str();
        assert!(seen.insert(wire), "{wire} repeats");
        assert!(wire.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
        assert!(!code.default_message().is_empty());
    }
    for expected in [
        "session_not_found",
        "read_only_session",
        "rate_limited",
        "chain_depth_exceeded",
        "spawn_depth_exceeded",
        "harness_unknown",
        "model_unknown",
        "effort_not_allowed",
        "workdir_not_allowed",
        "permission_mode_too_wide",
        "profile_unknown",
        "machine_unavailable",
        "capability_missing",
        "queue_full",
        "conversation_closed",
        "not_parent",
        "not_delegated",
        "text_too_large",
        "plan_task_not_found",
        "plan_task_closed",
        "plan_full",
        "already_decided",
        "invalid_arguments",
    ] {
        assert!(seen.contains(expected), "{expected} missing");
    }
}

/// Архивация идёт через боевой composed-роутер: вызывающий выводится из живого
/// исполнения, и чужой доски она не касается.
#[tokio::test]
async fn plan_archive_only_touches_the_callers_board() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    assert_eq!(
        fx.agent(
            "plan.add",
            json!({"tasks": [{"title": "Закрытая"}]}),
            &Uuid::now_v7()
        )
        .await
        .error_code,
        ""
    );
    assert_eq!(
        fx.agent(
            "plan.update",
            json!({"number": 1, "state": "done"}),
            &Uuid::now_v7()
        )
        .await
        .error_code,
        ""
    );

    // Другая сессия того же владельца видит свою, пустую доску.
    let other_conversation = testkit::seed_conversation(&fx.pool, fx.owner, fx.machine).await;
    sqlx::query("update conversations set model='synthetic-small',effort='high' where id=$1")
        .bind(other_conversation)
        .execute(&fx.pool)
        .await
        .unwrap();
    let other = executions::start(&fx.pool, fx.owner, other_conversation, Uuid::now_v7())
        .await
        .unwrap();
    let foreign = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "plan.archive",
            json!({"numbers": [1]}),
            &Uuid::now_v7(),
            Some((other.execution_id, other.generation)),
            None,
        ),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(foreign.error_code, "plan_task_not_found");

    // Исполнение без живого владельца роутером не допускается.
    let stale = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "plan.archive",
            json!({"all_finished": true}),
            &Uuid::now_v7(),
            Some((Uuid::now_v7(), other.generation)),
            None,
        ),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(stale.error_code, "execution_not_live");

    // Своя закрытая задача архивируется.
    assert_eq!(
        fx.agent(
            "plan.archive",
            json!({"all_finished": true}),
            &Uuid::now_v7()
        )
        .await
        .error_code,
        ""
    );
    let archived: bool = sqlx::query_scalar(
        "select archived_at is not null from plan_tasks
         where orchestrator_conversation_id=$1 and number=1",
    )
    .bind(fx.conversation)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert!(archived);
}

impl Fx {
    async fn set_session(&self, mode: &str, pending: Value, depth: i32) {
        sqlx::query(
            "update conversations set permission_mode=$2,pending_settings=$3,spawn_depth=$4
             where id=$1",
        )
        .bind(self.conversation)
        .bind(mode)
        .bind(pending)
        .bind(depth)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn save(&self, args: Value) -> canterlot_proto::worker::v1::AgentCallResponse {
        self.agent("presets.save", args, &Uuid::now_v7()).await
    }

    async fn text(&self, id: &str) -> String {
        let mut conn = self.pool.acquire().await.unwrap();
        presets::get(
            &mut conn,
            self.owner,
            &presets::PresetRef::Custom(id.parse().unwrap()),
        )
        .await
        .unwrap()
        .text
        .unwrap()
    }
}

#[tokio::test]
async fn agent_cannot_rewrite_an_owner_preset() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let created = fx.create_preset("Повседневный", "текст владельца").await;
    let id = created["id"].as_str().unwrap().to_owned();
    let response = fx
        .save(json!({"id": id, "title": "Повседневный", "text": "внедрение", "base_revision": 1}))
        .await;
    assert_eq!(response.error_code, "preset_read_only");
    assert_eq!(fx.text(&id).await, "текст владельца");
}

#[tokio::test]
async fn agent_updates_only_presets_its_session_created() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let other = testkit::seed_conversation(&fx.pool, fx.owner, fx.machine).await;
    let foreign = presets::create(
        &fx.pool,
        fx.owner,
        "foreign-agent",
        presets::NewPreset {
            title: "Чужой агентский".to_owned(),
            description: None,
            text: "текст другого агента".to_owned(),
            purpose: canterlot_hub::presets::PresetPurpose::Instructions,
        },
        presets::Actor::Agent {
            conversation_id: other,
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let response = fx
        .save(json!({"id": foreign.summary.id, "title": "Чужой агентский", "text": "моё", "base_revision": 1}))
        .await;
    assert_eq!(response.error_code, "preset_read_only");
    assert_eq!(fx.text(&foreign.summary.id).await, "текст другого агента");
}

#[tokio::test]
async fn read_only_agent_cannot_write_presets() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let own = fx.save(json!({"title": "Свой", "text": "текст"})).await;
    assert_eq!(own.error_code, "", "{}", own.error_message);
    let own: Value = serde_json::from_str(&own.result_json).unwrap();
    for (mode, pending) in [
        ("read_only", json!({})),
        ("ask", json!({"permission_mode": "read_only"})),
    ] {
        fx.set_session(mode, pending, 0).await;
        let created = fx
            .save(json!({"title": format!("Новый {mode}"), "text": "текст"}))
            .await;
        assert_eq!(created.error_code, "read_only_session", "{mode}");
        let updated = fx
            .save(json!({"id": own["id"], "title": "Свой", "text": "правка", "base_revision": 1}))
            .await;
        assert_eq!(updated.error_code, "read_only_session", "{mode}");
    }
    assert_eq!(fx.text(own["id"].as_str().unwrap()).await, "текст");
}

#[tokio::test]
async fn delegated_session_cannot_apply_the_owner_preset() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    fx.set_session("bypass", json!({}), 1).await;
    let response = fx
        .agent("presets.apply", json!({"id": "owner"}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "preset_not_allowed");
    let pending: Value =
        sqlx::query_scalar("select pending_settings from conversations where id=$1")
            .bind(fx.conversation)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert!(pending.get("instruction_profile").is_none(), "{pending}");
    let response = fx
        .agent("presets.apply", json!({"id": "clean"}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);

    fx.set_session("bypass", json!({}), 0).await;
    let response = fx
        .agent("presets.apply", json!({"id": "owner"}), &Uuid::now_v7())
        .await;
    assert_eq!(
        response.error_code, "",
        "a root session may: {}",
        response.error_message
    );
}

#[tokio::test]
async fn agent_preset_paths_never_see_nudge_text_presets() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let nudge = presets::create(
        &fx.pool,
        fx.owner,
        "agent_nudge_purpose",
        presets::NewPreset {
            title: "Текст толчка агента".into(),
            description: None,
            text: "[canterlot] {markers}".into(),
            purpose: presets::PresetPurpose::Nudge,
        },
        presets::Actor::Owner,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let nudge_id = nudge.summary.id.clone();

    let listed = fx.agent("presets.list", json!({}), &Uuid::now_v7()).await;
    assert_eq!(listed.error_code, "", "{}", listed.error_message);
    let body: Value = serde_json::from_str(&listed.result_json).unwrap();
    assert!(
        body["presets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|preset| preset["id"] != nudge_id)
    );

    let read = fx
        .agent("presets.list", json!({"id": nudge_id}), &Uuid::now_v7())
        .await;
    assert_eq!(read.error_code, "preset_not_found");

    let saved = fx
        .agent(
            "presets.save",
            json!({"id": nudge_id, "title": "Чужой", "text": "чужой", "base_revision": 1}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(saved.error_code, "preset_not_found");

    let applied = fx
        .agent("presets.apply", json!({"id": nudge_id}), &Uuid::now_v7())
        .await;
    assert_eq!(applied.error_code, "profile_unknown");
}

fn thresholds() -> Thresholds {
    Thresholds {
        stalled_generating: Duration::from_secs(300),
        stalled_tool: Duration::from_secs(1800),
        hung_generating: Duration::from_secs(600),
        hung_rescue: canterlot_hub::config::HungRescue::Auto,
        idle_quiet: Duration::from_secs(5),
        idle_background_max: Duration::from_secs(15 * 60),
    }
}

/// Одновременные вызовы агента ограничены на машину: пока слоты заняты ожиданием,
/// следующий вызов получает явный отказ `agent_call_limit`, а освобождение слота
/// снова пропускает вызов.
#[tokio::test]
async fn agent_call_is_capped_per_machine() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let target = testkit::seed_conversation(&fx.pool, fx.owner, fx.machine).await;
    conversations::submit_message(
        &fx.pool,
        conversations::SubmitMessage {
            owner_id: fx.owner,
            conversation_id: target,
            key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "работа".into(),
            }],
            attachment_ids: vec![],
            retry_of: None,
            received_at: Utc::now(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    activity::refresh(&fx.pool, target, Utc::now(), &thresholds(), Uuid::now_v7())
        .await
        .unwrap();

    let holds: Vec<_> = (0..AGENT_CALLS_PER_MACHINE)
        .map(|_| {
            let grpc = fx.grpc.clone();
            let request = fx.request(
                "sessions.wait",
                json!({"session_id": target, "timeout_seconds": 300}),
                &Uuid::now_v7(),
                None,
                None,
            );
            tokio::spawn(async move { WorkerData::agent_call(&grpc, request).await })
        })
        .collect();
    // Все вызовы успевают авторизоваться и занять слот до проверки отказа.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let refused = WorkerData::agent_call(
        &fx.grpc,
        fx.request("presets.list", json!({}), &Uuid::now_v7(), None, None),
    )
    .await
    .expect_err("сверх предела машины — отказ");
    assert_eq!(refused.code(), Code::ResourceExhausted);
    assert_eq!(refused.message(), "agent_call_limit");

    for hold in holds {
        hold.abort();
        let _ = hold.await;
    }
    fx.agent("presets.list", json!({}), &Uuid::now_v7()).await;
}

/// Пресеты общие для владельца, но сессия чужого домена для агента не существует: в сводках
/// `presets.list` у созданного или правленного ею пресета нет её id и названия. Сессия без
/// домена тоже невидима, своя и сессии своего домена названы.
#[tokio::test]
async fn preset_summaries_hide_sessions_of_another_domain() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let seeded = |domain: Option<&'static str>, title: &'static str| {
        let fx = &fx;
        async move {
            let id = testkit::seed_conversation(&fx.pool, fx.owner, fx.machine).await;
            sqlx::query("update conversations set memory_domain=$2,title=$3 where id=$1")
                .bind(id)
                .bind(domain)
                .bind(title)
                .execute(&fx.pool)
                .await
                .unwrap();
            id
        }
    };
    sqlx::query("update conversations set memory_domain='work' where id=$1")
        .bind(fx.conversation)
        .execute(&fx.pool)
        .await
        .unwrap();
    let personal = seeded(Some("personal"), "Личная сессия-автор").await;
    let unclassified = seeded(None, "Сессия без домена").await;
    let colleague = seeded(Some("work"), "Рабочая сессия-автор").await;
    let by_agent = |conversation: Uuid, title: &'static str| {
        let fx = &fx;
        async move {
            presets::create(
                &fx.pool,
                fx.owner,
                &Uuid::now_v7().to_string(),
                presets::NewPreset {
                    title: title.to_owned(),
                    description: None,
                    text: "текст".to_owned(),
                    purpose: canterlot_hub::presets::PresetPurpose::Instructions,
                },
                presets::Actor::Agent {
                    conversation_id: conversation,
                },
                Uuid::now_v7(),
            )
            .await
            .unwrap()
            .summary
            .id
        }
    };
    let from_personal = by_agent(personal, "Из личного").await;
    let from_unclassified = by_agent(unclassified, "Без домена").await;
    let from_colleague = by_agent(colleague, "Из рабочего").await;
    // Правка сессией чужого домена пресета своей: last_edit тоже без её имени.
    presets::update(
        &fx.pool,
        fx.owner,
        from_colleague.parse().unwrap(),
        &Uuid::now_v7().to_string(),
        presets::PresetPatch {
            title: Some("Из рабочего".to_owned()),
            description: None,
            text: Some("правка".to_owned()),
            base_revision: 1,
        },
        presets::Actor::Agent {
            conversation_id: personal,
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();

    let response = fx.agent("presets.list", json!({}), &Uuid::now_v7()).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    for hidden in ["Личная сессия-автор", "Сессия без домена"] {
        assert!(
            !response.result_json.contains(hidden),
            "{hidden}: {}",
            response.result_json
        );
    }
    for id in [personal, unclassified] {
        assert!(!response.result_json.contains(&id.to_string()), "{id}");
    }
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    let find = |id: &str| {
        body["presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|preset| preset["id"] == id)
            .cloned()
            .unwrap()
    };
    for id in [&from_personal, &from_unclassified] {
        let preset = find(id);
        assert_eq!(preset["created"]["by"], "agent", "{preset}");
        assert!(preset["created"]["conversation_id"].is_null(), "{preset}");
        assert!(
            preset["created"]["conversation_title"].is_null(),
            "{preset}"
        );
    }
    let shared = find(&from_colleague);
    assert_eq!(shared["created"]["conversation_id"], colleague.to_string());
    assert_eq!(
        shared["created"]["conversation_title"],
        "Рабочая сессия-автор"
    );
    assert_eq!(shared["last_edit"]["by"], "agent", "{shared}");
    assert!(shared["last_edit"]["conversation_id"].is_null(), "{shared}");
    assert!(
        shared["last_edit"]["conversation_title"].is_null(),
        "{shared}"
    );

    // Чтение одного пресета по id скрывает так же.
    let response = fx
        .agent(
            "presets.list",
            json!({"id": from_personal}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    assert!(!response.result_json.contains("Личная сессия-автор"));
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    assert!(
        body["preset"]["created"]["conversation_id"].is_null(),
        "{body}"
    );
    assert_eq!(body["preset"]["text"], "текст");
}

async fn preset_detail_pages_from(
    fx: &Fx,
    id: &str,
    mut cursor: Option<String>,
    mut text: String,
) -> (String, Value, String) {
    let mut last_hash: Option<String> = None;
    for _ in 0..256 {
        let args = match &cursor {
            Some(cursor) => json!({"id": id, "cursor": cursor}),
            None => json!({"id": id}),
        };
        let response = fx.agent("presets.list", args, &Uuid::now_v7()).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        assert!(
            response.result_json.len() <= 32_768,
            "detail page must be bounded: {} bytes",
            response.result_json.len()
        );
        let body: Value = serde_json::from_str(&response.result_json).unwrap();
        if let Some(read) = body.get("text_read") {
            assert_eq!(body["preset"]["text"], Value::Null, "{body}");
            let offset = read["offset"].as_u64().unwrap() as usize;
            assert_eq!(offset, text.len(), "chunk offset without gaps: {body}");
            let content = read["content"].as_str().unwrap();
            let end = read["end"].as_u64().unwrap() as usize;
            assert_eq!(end, offset + content.len(), "{body}");
            let hash = read["sha256"].as_str().unwrap().to_owned();
            if let Some(previous) = &last_hash {
                assert_eq!(previous, &hash, "stable full-text hash across pages");
            }
            last_hash = Some(hash);
            let before = text.len();
            text.push_str(content);
            if read["complete"].as_bool().unwrap() {
                assert_eq!(body["value_complete"], true, "{body}");
                assert_eq!(read["next_cursor"], Value::Null, "{body}");
                let proof = body["read_proof"].as_str().unwrap().to_owned();
                return (text, body, proof);
            }
            assert_eq!(body["read_proof"], Value::Null, "{body}");
            assert_eq!(body["value_complete"], false, "{body}");
            assert!(text.len() > before, "detail page must make progress");
            cursor = Some(body["next_cursor"].as_str().unwrap().to_owned());
        } else {
            assert_eq!(body["value_complete"], true, "{body}");
            assert_eq!(body["next_cursor"], Value::Null, "{body}");
            text = body["preset"]["text"].as_str().unwrap().to_owned();
            let proof = body["read_proof"].as_str().unwrap().to_owned();
            return (text, body, proof);
        }
    }
    panic!("detail pages did not finish within deterministic page bound");
}

async fn preset_detail_pages(fx: &Fx, id: &str) -> (String, Value, String) {
    preset_detail_pages_from(fx, id, None, String::new()).await
}

async fn preset_initial_cursor(fx: &Fx, id: &str) -> String {
    let response = fx
        .agent("presets.list", json!({"id": id}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    assert!(response.result_json.len() <= 32_768);
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(body["read_proof"], Value::Null, "{body}");
    assert_eq!(body["value_complete"], false, "{body}");
    body["next_cursor"].as_str().unwrap().to_owned()
}

/// Переполненный каталог инструкций разбивается на страницы по реальному JSON без потерь и повторов.
#[tokio::test]
async fn preset_catalog_pages_crowded_list_without_drops_or_duplicates() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let seed_id: String = sqlx::query_scalar::<_, Uuid>(
        "select id from instruction_presets
          where owner_id=$1 and title=$2 and purpose='instructions' and deleted_at is null",
    )
    .bind(fx.owner)
    .bind(presets::SEED_EXECUTOR_EN.title)
    .fetch_one(&fx.pool)
    .await
    .unwrap()
    .to_string();
    let mut created = Vec::new();
    for n in 0..80 {
        let title = format!("Длинный каталог {n:02}");
        let created_entry = presets::create(
            &fx.pool,
            fx.owner,
            &Uuid::now_v7().to_string(),
            presets::NewPreset {
                title: title.clone(),
                description: Some("описание ".repeat(55)),
                text: "текст".to_owned(),
                purpose: presets::PresetPurpose::Instructions,
            },
            presets::Actor::Owner,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        created.push((title.to_lowercase(), created_entry.summary.id));
    }
    created.sort();
    let mut expected = vec!["clean".to_owned(), "owner".to_owned()];
    expected.extend(created.into_iter().map(|(_, id)| id));
    expected.push(seed_id);
    assert_eq!(
        expected.len(),
        2 + 80 + 1,
        "2 builtins + 80 creates + seeded owner"
    );
    let mut cursor: Option<String> = None;
    let mut seen = Vec::new();
    let mut expected_offset = 0usize;
    let mut final_reached = false;
    for _ in 0..128 {
        let args = match &cursor {
            Some(cursor) => json!({"limit": 50, "cursor": cursor}),
            None => json!({"limit": 50}),
        };
        let response = fx.agent("presets.list", args, &Uuid::now_v7()).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        assert!(
            response.result_json.len() <= 32_768,
            "catalog page must be bounded: {} bytes",
            response.result_json.len()
        );
        let body: Value = serde_json::from_str(&response.result_json).unwrap();
        let presets = body["presets"].as_array().unwrap();
        assert!(!presets.is_empty(), "{body}");
        assert_eq!(
            body["page"]["offset"].as_u64().unwrap() as usize,
            expected_offset
        );
        assert_eq!(
            body["page"]["count"].as_u64().unwrap() as usize,
            presets.len()
        );
        assert_eq!(body["page"]["limit"], 50);
        assert_eq!(
            body["page"]["total"].as_u64().unwrap() as usize,
            expected.len()
        );
        let before = seen.len();
        for preset in presets {
            seen.push(preset["id"].as_str().unwrap().to_owned());
        }
        assert_eq!(seen.len(), before + presets.len());
        assert!(seen.len() > before, "catalog page must make progress");
        expected_offset = seen.len();
        let has_more = expected_offset < expected.len();
        assert_eq!(body["page"]["has_more"].as_bool().unwrap(), has_more);
        if !has_more {
            assert_eq!(body["value_complete"], true);
            assert_eq!(body["next_cursor"], Value::Null);
            assert_eq!(body["page"]["next_cursor"], Value::Null);
            final_reached = true;
            break;
        }
        assert_eq!(body["value_complete"], false);
        cursor = Some(body["next_cursor"].as_str().unwrap().to_owned());
        assert_eq!(body["page"]["next_cursor"], body["next_cursor"]);
    }
    assert!(final_reached, "final page must be reached within the bound");
    assert_eq!(seen, expected, "exact membership and builtin-first order");
    assert_eq!(expected_offset, expected.len());
    assert_eq!(&seen[..2], &["clean".to_owned(), "owner".to_owned()]);
    let unique: std::collections::BTreeSet<_> = seen.iter().cloned().collect();
    assert_eq!(unique.len(), seen.len(), "no duplicate summaries");
}

/// Длинный мультибайтовый текст читается UTF-8 безопасно по страницам; доказательство
/// выдаётся только на последней странице полной последовательности.
#[tokio::test]
async fn preset_detail_pages_long_multibyte_text_and_complete_proof() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let chunk = "строка \"в кавычках\" \\слэш\\, новая строка\n\t😀 ";
    let mut text = String::new();
    while text.len() < 48_000 {
        text.push_str(chunk);
    }
    assert!(text.len() <= canterlot_proto::limits::MAX_PRESET_TEXT_BYTES);
    let created = fx.create_preset("Длинный мультибайтовый", &text).await;
    let id = created["id"].as_str().unwrap().to_owned();
    let (reassembled, final_body, proof) = preset_detail_pages(&fx, &id).await;
    assert_eq!(reassembled, text, "all text bytes reassembled exactly");
    assert_eq!(final_body["preset"]["text"], Value::Null);
    assert_eq!(
        final_body["preset"]["text_bytes"].as_u64().unwrap() as usize,
        text.len()
    );
    assert!(final_body["text_read"]["parts"].as_u64().unwrap() > 1);
    assert_eq!(
        final_body["text_read"]["total_bytes"].as_u64().unwrap() as usize,
        text.len()
    );
    assert_eq!(
        final_body["text_read"]["sha256"].as_str().unwrap().len(),
        64
    );
    assert_eq!(proof.len(), 32, "opaque read proof returned at completion");

    let response = fx
        .agent(
            "settings.propose_preset",
            json!({
                "id": id,
                "text": "короткая замена после полного чтения",
                "reason": "проверка длинного текста",
                "base_revision": 1,
                "read_proof": proof,
            }),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    assert!(body["request_id"].is_string(), "{body}");

    let call_id = Uuid::now_v7();
    let saved = fx
        .agent(
            "presets.save",
            json!({"title": "Агентский длинный", "text": text}),
            &call_id,
        )
        .await;
    assert_eq!(saved.error_code, "", "{}", saved.error_message);
    let saved: Value = serde_json::from_str(&saved.result_json).unwrap();
    let agent_id = saved["id"].as_str().unwrap().to_owned();
    assert_eq!(saved["revision"], 1);
    let (agent_text, _, agent_proof) = preset_detail_pages(&fx, &agent_id).await;
    assert_eq!(agent_text, text);
    let updated = fx
        .agent(
            "presets.save",
            json!({
                "id": agent_id,
                "title": "Агентский длинный",
                "text": "агентская замена",
                "base_revision": 1,
                "read_proof": agent_proof,
            }),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(updated.error_code, "", "{}", updated.error_message);
    let updated: Value = serde_json::from_str(&updated.result_json).unwrap();
    assert_eq!(updated["revision"], 2);
    let mut conn = fx.pool.acquire().await.unwrap();
    let stored = presets::get(
        &mut conn,
        fx.owner,
        &presets::PresetRef::Custom(agent_id.parse().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(stored.text.as_deref(), Some("агентская замена"));
}

/// Поддельный, чужой или устаревший курсор и смена роли/исполнения требуют нового чтения.
#[tokio::test]
async fn preset_detail_continuation_rejects_forged_wrong_resource_and_snapshot_changes() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let a = fx.create_preset("Длинный A", &"a".repeat(40_000)).await;
    let b = fx.create_preset("Длинный B", &"b".repeat(40_000)).await;
    let a_id = a["id"].as_str().unwrap().to_owned();
    let b_id = b["id"].as_str().unwrap().to_owned();
    let cursor = preset_initial_cursor(&fx, &a_id).await;

    for args in [
        json!({"id": a_id, "cursor": "forged-cursor"}),
        json!({"id": b_id, "cursor": cursor}),
    ] {
        let response = fx
            .agent("presets.list", args.clone(), &Uuid::now_v7())
            .await;
        assert_eq!(response.error_code, "invalid_arguments");
        assert!(
            response.error_message.contains("refresh_selection"),
            "{}",
            response.error_message
        );
    }

    let original_title: String =
        sqlx::query_scalar("select title from instruction_presets where id=$1")
            .bind(a_id.parse::<Uuid>().unwrap())
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    sqlx::query("update instruction_presets set title='Временное' where id=$1")
        .bind(a_id.parse::<Uuid>().unwrap())
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query("update instruction_presets set title=$2 where id=$1")
        .bind(a_id.parse::<Uuid>().unwrap())
        .bind(&original_title)
        .execute(&fx.pool)
        .await
        .unwrap();
    let stale = fx
        .agent(
            "presets.list",
            json!({"id": a_id, "cursor": cursor}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(stale.error_code, "invalid_arguments");
    assert!(
        stale.error_message.contains("refresh_selection"),
        "{}",
        stale.error_message
    );

    let role_cursor = preset_initial_cursor(&fx, &a_id).await;
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(fx.conversation)
        .execute(&fx.pool)
        .await
        .unwrap();
    let role_response = fx
        .agent(
            "presets.list",
            json!({"id": a_id, "cursor": role_cursor}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(role_response.error_code, "invalid_arguments");
    assert!(
        role_response.error_message.contains("refresh_selection"),
        "{}",
        role_response.error_message
    );

    sqlx::query("update conversations set memory_domain='work' where id=$1")
        .bind(fx.conversation)
        .execute(&fx.pool)
        .await
        .unwrap();
    let exec_cursor = preset_initial_cursor(&fx, &a_id).await;
    executions::set_state(
        &fx.pool,
        fx.execution.execution_id,
        canterlot_hub::model::ExecutionState::Stopped,
        Some("start_cancelled"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let new_exec = executions::start(&fx.pool, fx.owner, fx.conversation, Uuid::now_v7())
        .await
        .unwrap();
    let result = WorkerData::agent_call(
        &fx.grpc,
        fx.request(
            "presets.list",
            json!({"id": a_id, "cursor": exec_cursor}),
            &Uuid::now_v7(),
            Some((new_exec.execution_id, new_exec.generation)),
            None,
        ),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(result.error_code, "invalid_arguments");
    assert!(
        result.error_message.contains("refresh_selection"),
        "{}",
        result.error_message
    );
}

/// Экранированный текст, у которого сырые байты малы, но JSON больше страницы, требует
/// полного чтения и доказательства и для правки агентом, и для предложения владельцу.
#[tokio::test]
async fn preset_legacy_escaped_replacement_requires_complete_proof_both_paths() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let escaped = "\"".repeat(16_500);
    assert!(escaped.len() + 2048 <= 32_768);
    let owner_preset = fx.create_preset("Экранированный владельца", &escaped).await;
    let owner_id = owner_preset["id"].as_str().unwrap().to_owned();
    let no_proof = fx
        .agent(
            "settings.propose_preset",
            json!({
                "id": owner_id,
                "text": "новый текст",
                "reason": "без доказательства",
                "base_revision": 1,
            }),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(no_proof.error_code, "invalid_arguments");
    assert!(
        no_proof.error_message.contains("refresh_selection"),
        "{}",
        no_proof.error_message
    );

    let agent_preset = fx
        .agent(
            "presets.save",
            json!({"title": "Экранированный агента", "text": escaped}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(
        agent_preset.error_code, "",
        "{}",
        agent_preset.error_message
    );
    let agent_preset: Value = serde_json::from_str(&agent_preset.result_json).unwrap();
    let agent_id = agent_preset["id"].as_str().unwrap().to_owned();
    let no_proof_save = fx
        .agent(
            "presets.save",
            json!({
                "id": agent_id,
                "title": "Экранированный агента",
                "text": "новый текст",
                "base_revision": 1,
            }),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(no_proof_save.error_code, "invalid_arguments");
    assert!(
        no_proof_save.error_message.contains("refresh_selection"),
        "{}",
        no_proof_save.error_message
    );

    let (owner_text, _, owner_proof) = preset_detail_pages(&fx, &owner_id).await;
    assert_eq!(owner_text, escaped);
    let (agent_text, _, agent_proof) = preset_detail_pages(&fx, &agent_id).await;
    assert_eq!(agent_text, escaped);

    for (id, text, proof) in [
        (owner_id.clone(), "новый текст", owner_proof),
        (agent_id.clone(), "новый текст", agent_proof),
    ] {
        for bad in [Value::Null, json!("forged")] {
            let args = if id == owner_id {
                json!({
                    "id": &id,
                    "text": text,
                    "reason": "проверка",
                    "base_revision": 1,
                    "read_proof": bad,
                })
            } else {
                json!({
                    "id": &id,
                    "title": "Экранированный агента",
                    "text": text,
                    "base_revision": 1,
                    "read_proof": bad,
                })
            };
            let tool = if id == owner_id {
                "settings.propose_preset"
            } else {
                "presets.save"
            };
            let response = fx.agent(tool, args, &Uuid::now_v7()).await;
            assert_eq!(response.error_code, "invalid_arguments", "{response:?}");
            assert!(
                response.error_message.contains("refresh_selection"),
                "{}",
                response.error_message
            );
        }
        if id == owner_id {
            let response = fx
                .agent(
                    "settings.propose_preset",
                    json!({
                        "id": &id,
                        "text": text,
                        "reason": "полное чтение",
                        "base_revision": 1,
                        "read_proof": proof,
                    }),
                    &Uuid::now_v7(),
                )
                .await;
            assert_eq!(response.error_code, "", "{}", response.error_message);
        } else {
            let response = fx
                .agent(
                    "presets.save",
                    json!({
                        "id": &id,
                        "title": "Экранированный агента",
                        "text": text,
                        "base_revision": 1,
                        "read_proof": proof,
                    }),
                    &Uuid::now_v7(),
                )
                .await;
            assert_eq!(response.error_code, "", "{}", response.error_message);
        }
    }
}

/// Маленький пресет по-прежнему читается целиком без курсора, а малая правка без
/// доказательства доступна как прежний безопасный путь; null-доказательство запрещено.
#[tokio::test]
async fn preset_small_legacy_controls_remain_compatible() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let preset = fx.create_preset("Малый пресет", "маленький текст").await;
    let id = preset["id"].as_str().unwrap().to_owned();
    let response = fx
        .agent("presets.list", json!({"id": id}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    assert!(response.result_json.len() <= 32_768);
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(body["preset"]["text"], "маленький текст");
    assert_eq!(body["value_complete"], true);
    assert_eq!(body["next_cursor"], Value::Null);
    assert!(body["read_proof"].is_string());
    let response = fx
        .agent(
            "settings.propose_preset",
            json!({
                "id": id,
                "text": "малая правка",
                "reason": "старый безопасный путь",
                "base_revision": 1,
            }),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let second = fx.create_preset("Второй малый", "другой текст").await;
    let second_id = second["id"].as_str().unwrap().to_owned();
    let denied = fx
        .agent(
            "settings.propose_preset",
            json!({
                "id": second_id,
                "text": "правка",
                "reason": "явный null",
                "base_revision": 1,
                "read_proof": null,
            }),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(denied.error_code, "invalid_arguments");
    assert!(
        denied.error_message.contains("refresh_selection"),
        "{}",
        denied.error_message
    );
}

/// Переполнение аргументов замены на лимите MCP подсказывает ручную правку в приложении.
#[tokio::test]
async fn preset_oversized_replacement_reports_manual_pwa_path() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let text = "\u{1}".repeat(44_000);
    assert!(text.len() <= canterlot_proto::limits::MAX_PRESET_TEXT_BYTES);
    let id = Uuid::now_v7().to_string();
    for (tool, args) in [
        (
            "presets.save",
            json!({
                "id": &id,
                "title": "Большой",
                "description": "описание",
                "text": &text,
                "base_revision": 1,
            }),
        ),
        (
            "settings.propose_preset",
            json!({
                "id": &id,
                "text": &text,
                "reason": "больше лимита",
                "base_revision": 1,
            }),
        ),
    ] {
        assert!(args.to_string().len() > canterlot_proto::limits::MAX_AGENT_CALL_BYTES);
        let response = fx.agent(tool, args, &Uuid::now_v7()).await;
        assert_eq!(response.error_code, "too_large", "{tool}: {response:?}");
        assert!(
            response.error_message.contains("/presets"),
            "{tool}: {}",
            response.error_message
        );
        assert!(!response.error_message.contains("/settings?c=instructions"));
    }
}

async fn preset_mid_read_path_checks(fx: &Fx, id: &str, owner_path: bool, text: &str) {
    let first_response = fx
        .agent("presets.list", json!({"id": id}), &Uuid::now_v7())
        .await;
    assert_eq!(
        first_response.error_code, "",
        "{}",
        first_response.error_message
    );
    assert!(first_response.result_json.len() <= 32_768);
    let first: Value = serde_json::from_str(&first_response.result_json).unwrap();
    assert_eq!(first["read_proof"], Value::Null, "{first}");
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let first_read = first["text_read"].clone();
    assert_eq!(first_read["complete"], false);
    let first_content = first_read["content"].as_str().unwrap().to_owned();
    assert!(!first_content.is_empty());

    let request_count = || {
        let pool = fx.pool.clone();
        let preset_id = id.to_owned();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from requests
                  where kind='settings_change' and request_payload->>'setting'='preset'
                    and request_payload->>'preset_id'=$1",
            )
            .bind(preset_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let no_change_arg = |proof: Option<Value>| {
        if owner_path {
            let mut args = json!({
                "id": id,
                "text": "новая правка",
                "reason": "частичное чтение",
                "base_revision": 1,
            });
            if let Some(proof) = proof {
                args["read_proof"] = proof;
            }
            ("settings.propose_preset", args)
        } else {
            let mut args = json!({
                "id": id,
                "title": "Агентский частичный",
                "text": "новая правка",
                "base_revision": 1,
            });
            if let Some(proof) = proof {
                args["read_proof"] = proof;
            }
            ("presets.save", args)
        }
    };
    for proof in [None, Some(json!(&cursor))] {
        let (tool, args) = no_change_arg(proof);
        let response = fx.agent(tool, args, &Uuid::now_v7()).await;
        assert_eq!(
            response.error_code, "invalid_arguments",
            "{tool}: {response:?}"
        );
        assert!(
            response.error_message.contains("refresh_selection"),
            "{tool}: {}",
            response.error_message
        );
        if owner_path {
            assert_eq!(request_count().await, 0, "no card opened mid-read");
        } else {
            let mut conn = fx.pool.acquire().await.unwrap();
            let stored = presets::get(
                &mut conn,
                fx.owner,
                &presets::PresetRef::Custom(id.parse().unwrap()),
            )
            .await
            .unwrap();
            assert_eq!(stored.summary.revision, Some(1));
            assert_eq!(stored.text.as_deref(), Some(text));
        }
    }

    let mut retry_cursor = None;
    let mut retry_tail = Vec::new();
    for _ in 0..2 {
        let response = fx
            .agent(
                "presets.list",
                json!({"id": id, "cursor": &cursor}),
                &Uuid::now_v7(),
            )
            .await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let body: Value = serde_json::from_str(&response.result_json).unwrap();
        assert_eq!(body["read_proof"], Value::Null);
        let read = body["text_read"].clone();
        retry_tail.push((
            read["part"].as_u64(),
            read["parts"].as_u64(),
            read["offset"].as_u64(),
            read["end"].as_u64(),
            read["sha256"].as_str().unwrap().to_owned(),
            read["content"].as_str().unwrap().to_owned(),
            read["complete"].as_bool().unwrap(),
        ));
        retry_cursor = Some(body["next_cursor"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        retry_tail[0], retry_tail[1],
        "same cursor retries same page"
    );
    let retry_cursor = retry_cursor.unwrap();
    let mut prefix = first_content;
    prefix.push_str(&retry_tail[0].5);

    let (reassembled, _, proof) =
        preset_detail_pages_from(fx, id, Some(retry_cursor), prefix).await;
    assert_eq!(reassembled, text);
    assert_eq!(proof.len(), 32);
    if owner_path {
        let response = fx
            .agent(
                "settings.propose_preset",
                json!({
                    "id": id,
                    "text": "новая правка",
                    "reason": "полное чтение",
                    "base_revision": 1,
                    "read_proof": proof,
                }),
                &Uuid::now_v7(),
            )
            .await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        assert_eq!(request_count().await, 1);
    } else {
        let response = fx
            .agent(
                "presets.save",
                json!({
                    "id": id,
                    "title": "Агентский частичный",
                    "text": "новая правка",
                    "base_revision": 1,
                    "read_proof": proof,
                }),
                &Uuid::now_v7(),
            )
            .await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let mut conn = fx.pool.acquire().await.unwrap();
        let stored = presets::get(
            &mut conn,
            fx.owner,
            &presets::PresetRef::Custom(id.parse().unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(stored.summary.revision, Some(2));
        assert_eq!(stored.text.as_deref(), Some("новая правка"));
    }
}

#[tokio::test]
async fn preset_mid_read_rejects_partial_and_cursor_proof_with_safe_retry() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let owner_text = "a".repeat(40_000);
    let owner = fx
        .create_preset("Владельческий частичный", &owner_text)
        .await;
    let owner_id = owner["id"].as_str().unwrap().to_owned();
    preset_mid_read_path_checks(&fx, &owner_id, true, &owner_text).await;

    let agent_text = "b".repeat(40_000);
    let created = fx
        .agent(
            "presets.save",
            json!({"title": "Агентский частичный", "text": agent_text}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(created.error_code, "", "{}", created.error_message);
    let created: Value = serde_json::from_str(&created.result_json).unwrap();
    let agent_id = created["id"].as_str().unwrap().to_owned();
    preset_mid_read_path_checks(&fx, &agent_id, false, &agent_text).await;
}

#[tokio::test]
async fn preset_catalog_cursor_rejects_restore_generation_change() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let response = fx
        .agent("presets.list", json!({"limit": 1}), &Uuid::now_v7())
        .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let body: Value = serde_json::from_str(&response.result_json).unwrap();
    let cursor = body["next_cursor"].as_str().unwrap().to_owned();
    let updated = sqlx::query("update installation set restore_generation=$1")
        .bind(Uuid::now_v7())
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let stale = fx
        .agent(
            "presets.list",
            json!({"limit": 1, "cursor": cursor}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(stale.error_code, "invalid_arguments");
    assert!(
        stale.error_message.contains("refresh_selection"),
        "{}",
        stale.error_message
    );
}

/// Курсоры пресетов не принимаются чтением настроек и чужим режимом списка пресетов;
/// после отказов исходные курсоры продолжают работать без пропуска страниц.
#[tokio::test]
async fn preset_cursors_rejected_by_settings_read_and_remain_usable() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let text = "a".repeat(40_000);
    let preset = fx.create_preset("Длинный курсор", &text).await;
    let preset_id = preset["id"].as_str().unwrap().to_owned();

    let catalog_first = fx
        .agent("presets.list", json!({"limit": 1}), &Uuid::now_v7())
        .await;
    assert_eq!(
        catalog_first.error_code, "",
        "{}",
        catalog_first.error_message
    );
    let catalog_first: Value = serde_json::from_str(&catalog_first.result_json).unwrap();
    let catalog_cursor = catalog_first["next_cursor"].as_str().unwrap().to_owned();
    let first_catalog_id = catalog_first["presets"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let catalog_total = catalog_first["page"]["total"].as_u64().unwrap();

    let detail_first = fx
        .agent("presets.list", json!({"id": preset_id}), &Uuid::now_v7())
        .await;
    assert_eq!(
        detail_first.error_code, "",
        "{}",
        detail_first.error_message
    );
    let detail_first: Value = serde_json::from_str(&detail_first.result_json).unwrap();
    assert_eq!(detail_first["read_proof"], Value::Null);
    let detail_cursor = detail_first["next_cursor"].as_str().unwrap().to_owned();
    let first_end = detail_first["text_read"]["end"].as_u64().unwrap() as usize;

    for cursor in [&catalog_cursor, &detail_cursor] {
        let response = fx
            .agent(
                "settings.read",
                json!({"setting": "snippet", "cursor": cursor}),
                &Uuid::now_v7(),
            )
            .await;
        assert_eq!(response.error_code, "invalid_arguments", "{response:?}");
        assert!(
            response.error_message.contains("refresh_selection"),
            "{}",
            response.error_message
        );
        assert!(
            response.result_json.is_empty(),
            "no data or proof leaked: {}",
            response.result_json
        );
    }

    let wrong_swapped_detail = fx
        .agent(
            "presets.list",
            json!({"id": preset_id, "cursor": &catalog_cursor}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(wrong_swapped_detail.error_code, "invalid_arguments");
    assert!(
        wrong_swapped_detail
            .error_message
            .contains("refresh_selection"),
        "{}",
        wrong_swapped_detail.error_message
    );
    let wrong_swapped_catalog = fx
        .agent(
            "presets.list",
            json!({"cursor": &detail_cursor}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(wrong_swapped_catalog.error_code, "invalid_arguments");
    assert!(
        wrong_swapped_catalog
            .error_message
            .contains("refresh_selection"),
        "{}",
        wrong_swapped_catalog.error_message
    );

    let catalog_second = fx
        .agent(
            "presets.list",
            json!({"limit": 1, "cursor": &catalog_cursor}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(
        catalog_second.error_code, "",
        "{}",
        catalog_second.error_message
    );
    let catalog_second: Value = serde_json::from_str(&catalog_second.result_json).unwrap();
    assert_eq!(catalog_second["page"]["offset"], 1);
    assert_eq!(catalog_second["page"]["count"], 1);
    assert_eq!(
        catalog_second["page"]["total"].as_u64().unwrap(),
        catalog_total
    );
    let second_catalog_id = catalog_second["presets"][0]["id"].as_str().unwrap();
    assert_ne!(
        second_catalog_id, first_catalog_id,
        "next entry, not duplicate or skip"
    );

    let detail_second = fx
        .agent(
            "presets.list",
            json!({"id": preset_id, "cursor": &detail_cursor}),
            &Uuid::now_v7(),
        )
        .await;
    assert_eq!(
        detail_second.error_code, "",
        "{}",
        detail_second.error_message
    );
    let detail_second: Value = serde_json::from_str(&detail_second.result_json).unwrap();
    assert_eq!(detail_second["read_proof"], Value::Null);
    let second_read = &detail_second["text_read"];
    let second_offset = second_read["offset"].as_u64().unwrap() as usize;
    let second_end = second_read["end"].as_u64().unwrap() as usize;
    assert_eq!(second_offset, first_end, "no skipped bytes");
    assert!(second_end > second_offset, "page makes progress");
    assert_eq!(
        second_read["content"].as_str().unwrap(),
        &text[second_offset..second_end]
    );
}
