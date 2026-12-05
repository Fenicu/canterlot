//! Машина, где песочница Codex не работает: хаб отказывает тому, что без неё невозможно, —
//! сессии Codex в `read_only` и боковому чату (он всегда `read_only`). Прочее идёт как было.

use crate::support::cases::run_cases;
use axum::http::Method;
use canterlot_hub::{
    delivery::{
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{InputReceipt, apply_input_receipt},
    },
    executions,
    http::{self, AppState},
    model::ExecutionState,
    session::{CAPABILITY_GOALS_V1, CAPABILITY_SEND_NOW_V1, CAPABILITY_SIDE_CHAT_V1, TestLease},
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const REASON: &str = "bwrap_namespace_denied";
const CODE: &str = "codex_sandbox_unavailable";

struct Fixture {
    pool: PgPool,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    _lease: TestLease,
    _dir: tempfile::TempDir,
}

fn harness(name: &str, provider: &str, sandbox_unavailable: &str) -> HarnessInfo {
    let mut permission_modes: Vec<String> = ["owner", "ask", "bypass", "read_only"]
        .map(str::to_owned)
        .to_vec();
    // Воркер сам убирает `read_only`, когда песочницы нет.
    if !sandbox_unavailable.is_empty() {
        permission_modes.pop();
    }
    HarnessInfo {
        harness: name.into(),
        provider: provider.into(),
        title: name.into(),
        settings_midsession: true,
        settings_midsession_effort: Some(true),
        permission_modes,
        models: vec![ModelInfo {
            id: "model".into(),
            title: "Модель".into(),
            efforts: vec!["low".into()],
            ..Default::default()
        }],
        sandbox_unavailable: sandbox_unavailable.into(),
        ..Default::default()
    }
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let registry = deps.registry.clone();
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query(
            "insert into machines(id,owner_id,name,availability) values($1,$2,'Машина','available')",
        )
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        testkit::seed_test_session(&pool, owner).await;
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        let lease = registry.connect_for_tests(
            machine,
            &[
                "pilot_v1".to_owned(),
                "instructions_v1".to_owned(),
                CAPABILITY_SIDE_CHAT_V1.to_owned(),
                CAPABILITY_SEND_NOW_V1.to_owned(),
                CAPABILITY_GOALS_V1.to_owned(),
            ],
        );
        let fixture = Self {
            pool,
            client,
            owner,
            machine,
            _lease: lease,
            _dir: dir,
        };
        fixture.report(REASON).await;
        fixture
    }

    async fn report(&self, codex_sandbox: &str) {
        let report = MachineReport {
            worker_version: "test".into(),
            allowed_roots: vec!["/tmp".into()],
            os: "linux".into(),
            max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
            max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
            harnesses: vec![
                harness("codex", "codex", codex_sandbox),
                harness("claude_code", "claude", ""),
            ],
            ..Default::default()
        };
        canterlot_hub::machine_info::apply_report(
            &self.pool,
            self.owner,
            self.machine,
            &report,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let response = self
            .client
            .send(method, path, Some(&Uuid::now_v7().to_string()), body)
            .await;
        let value = if response.body.is_empty() {
            Value::Null
        } else {
            response.json()
        };
        (response.status.as_u16(), value)
    }

    async fn create(&self, harness: &str, mode: &str) -> (u16, Value) {
        self.send(
            Method::POST,
            "/api/v1/conversations",
            Some(
                json!({"machine_id":self.machine,"harness":harness,"workdir":"/tmp/w",
                        "model":"model","effort":"low","permission_mode":mode}),
            ),
        )
        .await
    }

    async fn conversation(&self, harness: &str, mode: &str) -> Uuid {
        let (status, body) = self.create(harness, mode).await;
        assert_eq!(status, 201, "{harness}/{mode}: {body}");
        body["conversation_id"].as_str().unwrap().parse().unwrap()
    }

    /// Родитель боковой копии: записанная нативная беседа и принятый ход.
    async fn parent(&self, harness: &str) -> Uuid {
        let id = self.conversation(harness, "bypass").await;
        sqlx::query("delete from executions where conversation_id=$1")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state,native_conversation_id)
             values($1,$2,100,'stopped','parent-native')",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .execute(&self.pool)
        .await
        .unwrap();
        testkit::seed_recorded_turn(&self.pool, id).await;
        id
    }

    async fn side(&self, parent: Uuid) -> (u16, Value) {
        self.send(
            Method::POST,
            &format!("/api/v1/conversations/{parent}/side"),
            None,
        )
        .await
    }

    async fn count(&self) -> i64 {
        sqlx::query_scalar("select count(*) from conversations")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn codex_side_chat_refused_without_sandbox() {
    let f = Fixture::new(testkit::db().await).await;
    let codex = f.parent("codex").await;
    let before = f.count().await;
    let (status, body) = f.side(codex).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    assert_eq!(f.count().await, before, "копия не заведена");

    // Другому харнессу той же машины боковой чат доступен.
    let claude = f.parent("claude_code").await;
    let (status, body) = f.side(claude).await;
    assert_eq!(status, 201, "{body}");

    // Песочница заработала (или воркер старый и поля не шлёт): копия заводится.
    f.report("").await;
    let (status, body) = f.side(codex).await;
    assert_eq!(status, 201, "{body}");
    // Уже заведённую копию с историей отказ не прячет.
    f.report(REASON).await;
    let (status, again) = f.side(codex).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["conversation_id"], body["conversation_id"]);
}

#[tokio::test]
async fn codex_read_only_start_refused_without_sandbox() {
    let f = Fixture::new(testkit::db().await).await;
    let before = f.count().await;
    let (status, body) = f.create("codex", "read_only").await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    assert_eq!(f.count().await, before);

    for mode in ["ask", "bypass", "owner"] {
        f.conversation("codex", mode).await;
    }
    f.conversation("claude_code", "read_only").await;
    f.report("").await;
    f.conversation("codex", "read_only").await;
}

#[tokio::test]
async fn codex_switch_to_read_only_refused_without_sandbox() {
    let f = Fixture::new(testkit::db().await).await;
    let codex = f.conversation("codex", "bypass").await;
    let path = format!("/api/v1/conversations/{codex}/settings");
    let (status, body) = f
        .send(
            Method::PATCH,
            &path,
            Some(json!({"permission_mode":"read_only"})),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    let (status, body) = f
        .send(Method::PATCH, &path, Some(json!({"permission_mode":"ask"})))
        .await;
    assert_eq!(status, 200, "{body}");

    let claude = f.conversation("claude_code", "bypass").await;
    let (status, body) = f
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{claude}/settings"),
            Some(json!({"permission_mode":"read_only"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn machine_snapshot_names_the_sandbox_reason() {
    let f = Fixture::new(testkit::db().await).await;
    let path = format!("/api/v1/machines/{}", f.machine);
    let codex = |machine: &Value| {
        machine["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == "codex")
            .unwrap()
            .clone()
    };
    let (status, machine) = f.send(Method::GET, &path, None).await;
    assert_eq!(status, 200, "{machine}");
    assert_eq!(codex(&machine)["sandbox_unavailable"], REASON);
    f.report("").await;
    let (_, machine) = f.send(Method::GET, &path, None).await;
    assert!(codex(&machine)["sandbox_unavailable"].is_null());
}

impl Fixture {
    /// Остановленное исполнение после принятого хода: так сессия ждёт «Возобновить».
    async fn stop(&self, id: Uuid) {
        sqlx::query("delete from executions where conversation_id=$1")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state,native_conversation_id)
             values($1,$2,100,'stopped','native')",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn resume(&self, id: Uuid) -> (u16, Value) {
        self.send(
            Method::POST,
            &format!("/api/v1/conversations/{id}/resume"),
            Some(json!({})),
        )
        .await
    }

    async fn executions(&self, id: Uuid) -> i64 {
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Режим, с которым хаб отправил последний запуск.
    async fn dispatched_mode(&self, id: Uuid) -> String {
        sqlx::query_scalar(
            "select c.payload->>'permission_mode' from commands c
               join executions e on e.id=c.execution_id
              where c.conversation_id=$1 and c.kind='start_execution'
              order by e.generation desc limit 1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn say(&self, id: Uuid) -> (u16, Value) {
        self.send(
            Method::POST,
            &format!("/api/v1/conversations/{id}/inputs"),
            Some(json!({"content":[{"type":"text","text":"вопрос"}]})),
        )
        .await
    }
}

#[tokio::test]
async fn saved_codex_read_only_session_does_not_start_after_the_sandbox_is_lost() {
    let f = Fixture::new(testkit::db().await).await;
    f.report("").await;
    let id = f.conversation("codex", "read_only").await;
    f.stop(id).await;
    f.report(REASON).await;

    let (status, body) = f.resume(id).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    let (status, body) = f
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{id}/executions"),
            None,
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    assert_eq!(f.executions(id).await, 1, "новый запуск не заведён");

    // Режим меняют, и сессия запускается с ним.
    let (status, body) = f
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{id}/settings"),
            Some(json!({"permission_mode":"bypass"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = f.resume(id).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(f.dispatched_mode(id).await, "bypass");

    // Другому харнессу той же машины `read_only` песочница Codex не нужна.
    let claude = f.conversation("claude_code", "read_only").await;
    f.stop(claude).await;
    let (status, body) = f.resume(claude).await;
    assert_eq!(status, 201, "{body}");
}

/// Ожидающие настройки, отброшенные перед запуском, возвращают действующий `read_only`:
/// проверяется режим, с которым запуск уйдёт, а не тот, что просили.
#[tokio::test]
async fn rejected_pending_settings_do_not_bring_back_read_only_without_the_sandbox() {
    let f = Fixture::new(testkit::db().await).await;
    f.report("").await;
    let id = f.conversation("codex", "read_only").await;
    f.stop(id).await;
    f.report(REASON).await;
    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(id)
        .bind(json!({"permission_mode":"gone"}))
        .execute(&f.pool)
        .await
        .unwrap();

    let (status, body) = f.resume(id).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    assert_eq!(f.executions(id).await, 1);
}

#[tokio::test]
async fn existing_codex_side_chat_does_not_start_after_the_sandbox_is_lost() {
    let f = Fixture::new(testkit::db().await).await;
    f.report("").await;
    let parent = f.parent("codex").await;
    let (status, body) = f.side(parent).await;
    assert_eq!(status, 201, "{body}");
    let side: Uuid = body["conversation_id"].as_str().unwrap().parse().unwrap();
    f.report(REASON).await;

    let (status, body) = f.say(side).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    assert_eq!(f.executions(side).await, 0, "копия не запущена");
    // История копии остаётся доступной.
    let (status, body) = f
        .send(Method::GET, &format!("/api/v1/conversations/{side}"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, again) = f.side(parent).await;
    assert_eq!(status, 200, "{again}");

    f.report("").await;
    let (status, body) = f.say(side).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(f.executions(side).await, 1);
}

/// Владелец попросил `read_only`, а машина потеряла песочницу: отбросить просьбу и запуститься
/// в прежнем, более широком режиме нельзя. Запуск отказывает, а переключение ждёт песочницы.
#[tokio::test]
async fn pending_switch_to_read_only_is_not_dropped_when_the_sandbox_is_lost() {
    let f = Fixture::new(testkit::db().await).await;
    for (mode, stale_model) in [("bypass", false), ("ask", false), ("bypass", true)] {
        f.report("").await;
        let id = f.conversation("codex", mode).await;
        f.stop(id).await;
        let path = format!("/api/v1/conversations/{id}");
        let (status, body) = f
            .send(
                Method::PATCH,
                &format!("{path}/settings"),
                Some(json!({"permission_mode":"read_only"})),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        // Заодно пропала выбранная модель: её отбрасывают, но не вместе с `read_only`.
        if stale_model {
            sqlx::query(
                "update conversations set pending_settings=pending_settings||'{\"model\":\"gone\"}'
                  where id=$1",
            )
            .bind(id)
            .execute(&f.pool)
            .await
            .unwrap();
        }
        f.report(REASON).await;

        let (status, body) = f.resume(id).await;
        assert_eq!(status, 409, "{mode}: {body}");
        assert_eq!(body["error"]["code"], CODE, "{body}");
        assert_eq!(f.executions(id).await, 1, "{mode}: запуска нет");
        let pending: Value =
            sqlx::query_scalar("select pending_settings from conversations where id=$1")
                .bind(id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(pending["permission_mode"], "read_only", "{mode}: {pending}");
        let (status, body) = f.send(Method::GET, &path, None).await;
        assert_eq!(status, 200, "{body}");

        // Песочница вернулась: отложенное переключение применяется.
        f.report("").await;
        let (status, body) = f.resume(id).await;
        assert_eq!(status, 201, "{mode}: {body}");
        assert_eq!(f.dispatched_mode(id).await, "read_only");
    }
}

/// Живое исполнение и всё, что нужно, чтобы выдавать ему вводы.
impl Fixture {
    /// Работающая сессия, заведённая, пока песочница на машине ещё работала.
    async fn running(&self, harness: &str, mode: &str) -> Uuid {
        self.report("").await;
        let id = self.conversation(harness, mode).await;
        let execution = executions::start(&self.pool, self.owner, id, Uuid::now_v7())
            .await
            .unwrap()
            .execution_id;
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(&self.pool, execution, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        id
    }

    async fn switch(&self, id: Uuid, mode: &str) {
        let (status, body) = self
            .send(
                Method::PATCH,
                &format!("/api/v1/conversations/{id}/settings"),
                Some(json!({"permission_mode":mode})),
            )
            .await;
        assert_eq!(status, 200, "{mode}: {body}");
    }

    /// Ввод владельца: id ввода и его команды.
    /// Команда управления целью через боевой роутер.
    async fn goal(&self, id: Uuid, action: &str, objective: Option<&str>) -> (u16, Value) {
        let body = match objective {
            Some(objective) => json!({"action":action,"objective":objective}),
            None => json!({"action":action}),
        };
        self.send(
            Method::POST,
            &format!("/api/v1/conversations/{id}/goal"),
            Some(body),
        )
        .await
    }

    async fn goal_commands(&self, id: Uuid) -> i64 {
        sqlx::query_scalar(
            "select count(*) from commands where conversation_id=$1 and kind='goal_command'",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn input(&self, id: Uuid) -> (Uuid, Uuid) {
        let (status, body) = self.say(id).await;
        assert_eq!(status, 201, "{body}");
        let field = |name: &str| body[name].as_str().unwrap().parse().unwrap();
        (field("input_id"), field("command_id"))
    }

    async fn dispatch(&self, id: Uuid) -> DispatchOutcome {
        dispatch_next(
            &self.pool,
            id,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into()],
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap()
    }

    async fn input_state(&self, input: Uuid) -> String {
        sqlx::query_scalar("select state from inputs where id=$1")
            .bind(input)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Настройки, с которыми команда доставки ушла машине.
    async fn sent_settings(&self, command: Uuid) -> Value {
        sqlx::query_scalar::<_, Option<Value>>(
            "select payload->'settings' from commands where id=$1",
        )
        .bind(command)
        .fetch_one(&self.pool)
        .await
        .unwrap()
        .unwrap_or(Value::Null)
    }

    /// Действующий режим сессии и то, что ждёт применения.
    async fn modes(&self, id: Uuid) -> (String, Value) {
        sqlx::query_as("select permission_mode,pending_settings from conversations where id=$1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn holds(&self, id: Uuid) -> Vec<Value> {
        let (status, body) = self
            .send(Method::GET, &format!("/api/v1/conversations/{id}"), None)
            .await;
        assert_eq!(status, 200, "{body}");
        body["holds"].as_array().unwrap().clone()
    }

    async fn accept(&self, command: Uuid) {
        for receipt in [
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::Accepted,
        ] {
            apply_input_receipt(&self.pool, command, 1, receipt, Uuid::now_v7())
                .await
                .unwrap();
        }
    }

    /// Работающая сессия, переключённая в `read_only`, после чего песочница пропала.
    async fn lost_before_read_only(&self, mode: &str) -> (Uuid, Uuid, Uuid) {
        let id = self.running("codex", mode).await;
        self.switch(id, "read_only").await;
        self.report(REASON).await;
        let (input, command) = self.input(id).await;
        (id, input, command)
    }
}

fn held(input: Uuid) -> Value {
    json!({"reason":CODE,"input_id":input})
}

fn dispatched(outcome: &DispatchOutcome) -> bool {
    matches!(outcome, DispatchOutcome::Dispatched { .. })
}

/// Ввод работающей сессии не уходит в прежнем, более широком режиме, а переключение ждёт.
async fn input_is_held_while_the_switch_to_read_only_cannot_apply(f: &Fixture) {
    for (mode, stale_model) in [
        ("bypass", false),
        ("ask", false),
        ("owner", false),
        ("bypass", true),
    ] {
        let (id, input, command) = f.lost_before_read_only(mode).await;
        // Заодно пропала выбранная модель: её отбрасывают, но не вместе с `read_only`.
        if stale_model {
            sqlx::query(
                "update conversations set pending_settings=pending_settings||'{\"model\":\"gone\"}'
                  where id=$1",
            )
            .bind(id)
            .execute(&f.pool)
            .await
            .unwrap();
        }
        let outcome = f.dispatch(id).await;
        assert!(!dispatched(&outcome), "{mode}: {outcome:?}");
        assert_eq!(f.input_state(input).await, "queued", "{mode}");
        assert_eq!(f.sent_settings(command).await, Value::Null, "{mode}");
        let (current, pending) = f.modes(id).await;
        assert_eq!(current, mode);
        assert_eq!(pending, json!({"permission_mode":"read_only"}), "{mode}");
        assert!(f.holds(id).await.contains(&held(input)), "{mode}");
        // Повторный обход ничего не меняет.
        assert!(!dispatched(&f.dispatch(id).await), "{mode}");
        assert_eq!(f.modes(id).await.1["permission_mode"], "read_only");
    }
}

async fn another_mode_releases_the_held_input(f: &Fixture) {
    let (id, input, command) = f.lost_before_read_only("ask").await;
    assert!(!dispatched(&f.dispatch(id).await));
    f.switch(id, "bypass").await;
    let outcome = f.dispatch(id).await;
    assert!(dispatched(&outcome), "{outcome:?}");
    assert_eq!(f.sent_settings(command).await["permission_mode"], "bypass");
    assert!(!f.holds(id).await.contains(&held(input)));
    f.accept(command).await;
    assert_eq!(f.modes(id).await, ("bypass".to_owned(), json!({})));
}

async fn returned_sandbox_releases_the_held_input_in_read_only(f: &Fixture) {
    let (id, input, command) = f.lost_before_read_only("bypass").await;
    assert!(!dispatched(&f.dispatch(id).await));
    f.report("").await;
    let outcome = f.dispatch(id).await;
    assert!(dispatched(&outcome), "{outcome:?}");
    assert_eq!(
        f.sent_settings(command).await["permission_mode"],
        "read_only"
    );
    assert!(!f.holds(id).await.contains(&held(input)));
    f.accept(command).await;
    assert_eq!(f.modes(id).await.0, "read_only");
}

/// Выбранный другой режим снимает удержание сразу, даже пока выдаче мешает что-то ещё.
async fn hold_goes_away_while_something_else_blocks_delivery(f: &Fixture) {
    let (id, input, _) = f.lost_before_read_only("bypass").await;
    assert!(!dispatched(&f.dispatch(id).await));
    f.switch(id, "bypass").await;
    let outcome = dispatch_next(
        &f.pool,
        id,
        GateInputs {
            machine_available: false,
            machine_reconciled: false,
            session_capabilities: Vec::new(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(!dispatched(&outcome), "{outcome:?}");
    assert!(!f.holds(id).await.contains(&held(input)));
}

async fn cancelled_input_takes_its_hold_away(f: &Fixture) {
    let (id, input, _) = f.lost_before_read_only("bypass").await;
    assert!(!dispatched(&f.dispatch(id).await));
    let (status, body) = f
        .send(
            Method::POST,
            &format!("/api/v1/inputs/{input}/cancel"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(f.dispatch(id).await, DispatchOutcome::Empty);
    assert!(!f.holds(id).await.contains(&held(input)));
    // Переключение остаётся: следующий ввод так же ждёт.
    let (next, _) = f.input(id).await;
    assert!(!dispatched(&f.dispatch(id).await));
    assert!(f.holds(id).await.contains(&held(next)));
}

/// «Отправить сейчас» влило бы ввод в ход, идущий в прежнем режиме.
async fn send_now_is_refused_while_the_switch_cannot_apply(f: &Fixture) {
    let id = f.running("codex", "bypass").await;
    let (_, first) = f.input(id).await;
    assert!(dispatched(&f.dispatch(id).await));
    f.accept(first).await;
    f.switch(id, "read_only").await;
    f.report(REASON).await;
    let (input, _) = f.input(id).await;

    let path = format!("/api/v1/conversations/{id}/inputs/{input}/send-now");
    let (status, body) = f.send(Method::POST, &path, None).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], CODE, "{body}");
    assert_eq!(f.input_state(input).await, "queued");

    f.switch(id, "bypass").await;
    let (status, body) = f.send(Method::POST, &path, None).await;
    assert_eq!(status, 200, "{body}");
}

/// Команда с `read_only` ушла до пропажи песочницы и вернулась отказом настроек: переключение
/// не теряется, и следующий ввод не идёт в прежнем режиме.
async fn rejection_after_the_loss_keeps_the_switch(f: &Fixture) {
    let id = f.running("codex", "bypass").await;
    f.switch(id, "read_only").await;
    let (_, command) = f.input(id).await;
    assert!(dispatched(&f.dispatch(id).await));
    f.report(REASON).await;
    apply_input_receipt(
        &f.pool,
        command,
        1,
        InputReceipt::RejectedBeforeTransmission {
            reason: "settings_unavailable".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(f.modes(id).await.1["permission_mode"], "read_only");
    let (next, _) = f.input(id).await;
    assert!(!dispatched(&f.dispatch(id).await));
    assert!(f.holds(id).await.contains(&held(next)));
}

/// Переключение не в `read_only`, другой харнесс и сессия, уже стоящая в `read_only`,
/// получают ввод как прежде.
async fn other_switches_are_delivered_as_before(f: &Fixture) {
    for (harness, mode, asked) in [
        ("codex", "ask", "bypass"),
        ("claude_code", "bypass", "read_only"),
    ] {
        let id = f.running(harness, mode).await;
        f.switch(id, asked).await;
        f.report(REASON).await;
        let (_, command) = f.input(id).await;
        let outcome = f.dispatch(id).await;
        assert!(dispatched(&outcome), "{harness}: {outcome:?}");
        assert_eq!(f.sent_settings(command).await["permission_mode"], asked);
    }
    let id = f.running("codex", "read_only").await;
    f.report(REASON).await;
    let (_, command) = f.input(id).await;
    assert!(dispatched(&f.dispatch(id).await));
    assert_eq!(f.sent_settings(command).await, Value::Null);
}

#[tokio::test]
async fn running_codex_input_waits_for_a_switch_to_read_only() {
    let f = Fixture::new(testkit::db().await).await;
    run_cases!(&f;
        input_is_held_while_the_switch_to_read_only_cannot_apply,
        another_mode_releases_the_held_input,
        returned_sandbox_releases_the_held_input_in_read_only,
        hold_goes_away_while_something_else_blocks_delivery,
        cancelled_input_takes_its_hold_away,
        send_now_is_refused_while_the_switch_cannot_apply,
        rejection_after_the_loss_keeps_the_switch,
        other_switches_are_delivered_as_before,
    );
}

/// Цель запускает ходы сама, поэтому постановка и возобновление не должны уходить в прежнем,
/// более широком режиме; снятие и пауза сужают работу и проходят.
#[tokio::test]
async fn codex_goal_refused_while_the_switch_to_read_only_cannot_apply() {
    let f = Fixture::new(testkit::db().await).await;
    let id = f.running("codex", "bypass").await;
    f.switch(id, "read_only").await;
    f.report(REASON).await;

    for (action, objective) in [("set", Some("цель")), ("resume", None)] {
        let (status, body) = f.goal(id, action, objective).await;
        assert_eq!(status, 409, "{action}: {body}");
        assert_eq!(body["error"]["code"], CODE, "{action}: {body}");
    }
    assert_eq!(f.goal_commands(id).await, 0, "команда цели не создана");

    for action in ["clear", "pause"] {
        let (status, body) = f.goal(id, action, None).await;
        assert_eq!(status, 200, "{action}: {body}");
    }

    f.switch(id, "bypass").await;
    let (status, body) = f.goal(id, "set", Some("цель")).await;
    assert_eq!(status, 200, "{body}");
}
