//! Машина, где песочница Codex не работает: хаб отказывает тому, что без неё невозможно, —
//! сессии Codex в `read_only` и боковому чату (он всегда `read_only`). Прочее идёт как было.

use axum::http::Method;
use canterlot_hub::{
    http::{self, AppState},
    session::{CAPABILITY_SIDE_CHAT_V1, TestLease},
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
