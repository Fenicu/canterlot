//! Только просмотр каталога навыков живого Codex: HTTP владельца через настоящий
//! роутер и поддельное соединение воркера. Воркер здесь — задача, отвечающая на
//! `RequestSessionCatalog` из очереди команд зарегистрированного сеанса; живой
//! супервизор и app-server проверяются тестами воркера.

use std::sync::{Arc, Mutex};

use axum::http::Method;
use canterlot_hub::{
    executions,
    http::{self, AppState},
    model::ExecutionState,
    session::{
        CAPABILITY_SESSION_CATALOG_CODEX_V1, CAPABILITY_SESSION_CATALOG_OPENCODE_V1,
        CAPABILITY_SESSION_CATALOG_PI_V1, Registry,
    },
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::{
    RequestSessionCatalog, SessionCatalogEntry, SessionCatalogEntryKind, SessionCatalogReply,
    SessionCatalogStatus, control_down,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

const WAIT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Clone)]
enum Mode {
    Ready(Vec<String>),
    Busy,
    Unavailable,
    /// Никогда не отвечает: ожидание хаба выходит по сроку.
    Silent,
    /// Ждёт освобождения, потом отвечает готовностью с этими именами.
    Gated(Arc<Notify>, Vec<String>),
    /// Отвечает готовностью с битым именем: хаб ответ не пропускает.
    Malformed,
    /// Отвечает строкой чужого вида: хаб ответ не пропускает.
    WrongKind,
}

struct Fixture {
    client: TestClient,
    anonymous: TestClient,
    registry: Registry,
    owner: Uuid,
    conversation: Uuid,
    execution: Uuid,
    mode: Arc<Mutex<Mode>>,
    requests: Arc<Mutex<usize>>,
    answering: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

fn entry(name: &str, harness: &str) -> SessionCatalogEntry {
    SessionCatalogEntry {
        selection_id: Uuid::now_v7().to_string(),
        kind: match harness {
            "pi" => SessionCatalogEntryKind::PiProjectSkill as i32,
            "opencode" => SessionCatalogEntryKind::OpencodeProjectSkill as i32,
            _ => SessionCatalogEntryKind::CodexProjectSkill as i32,
        },
        name: name.to_owned(),
    }
}

fn reply(request: RequestSessionCatalog, mode: &Mode) -> Option<SessionCatalogReply> {
    let harness = request.harness.clone();
    let (status, entries) = match mode {
        Mode::Ready(names) | Mode::Gated(_, names) => (
            SessionCatalogStatus::Ready as i32,
            names
                .iter()
                .map(|name| entry(name, &harness))
                .collect::<Vec<_>>(),
        ),
        Mode::Malformed => (
            SessionCatalogStatus::Ready as i32,
            vec![entry("a/b", &harness)],
        ),
        Mode::WrongKind => (
            SessionCatalogStatus::Ready as i32,
            vec![SessionCatalogEntry {
                selection_id: Uuid::now_v7().to_string(),
                kind: SessionCatalogEntryKind::CodexProjectSkill as i32,
                name: "review".to_owned(),
            }],
        ),
        Mode::Busy => (SessionCatalogStatus::Busy as i32, Vec::new()),
        Mode::Unavailable => (SessionCatalogStatus::Unavailable as i32, Vec::new()),
        Mode::Silent => return None,
    };
    Some(SessionCatalogReply {
        request: Some(request),
        status,
        snapshot_id: if status == SessionCatalogStatus::Ready as i32 {
            Uuid::now_v7().to_string()
        } else {
            String::new()
        },
        entries,
    })
}

async fn seed(
    pool: &PgPool,
    owner: Uuid,
    harness: &str,
    spawn_depth: i32,
    permission_mode: &str,
) -> (Uuid, Uuid, Uuid) {
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'box')")
        .bind(machine)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    let conversation = Uuid::now_v7();
    sqlx::query(
        "insert into conversations (id,owner_id,machine_id,harness,workdir,spawn_depth,permission_mode) \
         values($1,$2,$3,$4,'/work',$5,$6)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .bind(spawn_depth)
    .bind(permission_mode)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into queue_state (conversation_id,hold_reasons) values($1,'[]')")
        .bind(conversation)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into conversation_derived(conversation_id,activity_state,activity_evidence) \
         values($1,'idle','{\"kind\":\"idle\",\"last_turn_at\":null,\"background_work\":null}')",
    )
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    let correlation = Uuid::now_v7();
    let started = executions::start(pool, owner, conversation, correlation)
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, started.execution_id, state, None, correlation)
            .await
            .unwrap();
    }
    (machine, conversation, started.execution_id)
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        Fixture::new_named(
            pool,
            "codex",
            &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()],
        )
        .await
    }

    async fn new_named(pool: PgPool, harness: &str, capabilities: &[String]) -> Self {
        Self::build(pool, harness, capabilities, true).await
    }

    /// Выпускная сборка без тестового рубильника: каталог снаружи недоступен.
    async fn new_released(pool: PgPool) -> Self {
        Self::build(
            pool,
            "codex",
            &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()],
            false,
        )
        .await
    }

    async fn build(pool: PgPool, harness: &str, capabilities: &[String], test_seam: bool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let registry = deps.registry.clone();
        let owner = deps.installation.owner_id;
        let state = AppState::new(deps);
        let state = if test_seam {
            state.with_project_skills_catalog_for_tests()
        } else {
            state
        };
        let router = http::router(state);
        let client = TestClient::in_process(router.clone()).as_owner();
        let anonymous = TestClient::in_process(router);
        let (machine, conversation, execution) = seed(&pool, owner, harness, 0, "owner").await;
        let mode = Arc::new(Mutex::new(Mode::Ready(vec!["Проверка".to_owned()])));
        let requests = Arc::new(Mutex::new(0usize));
        let mut lease = registry.connect_for_tests(machine, capabilities);
        let answering_registry = registry.clone();
        let mode_task = mode.clone();
        let requests_task = requests.clone();
        let answering = tokio::spawn(async move {
            while let Some(message) = lease.commands().recv().await {
                if let Some(control_down::Msg::RequestSessionCatalog(request)) = message.msg {
                    *requests_task.lock().unwrap() += 1;
                    let current = mode_task.lock().unwrap().clone();
                    if let Mode::Gated(gate, _) = &current {
                        gate.notified().await;
                    }
                    let Some(reply) = reply(request, &current) else {
                        continue;
                    };
                    let connection = answering_registry
                        .session_info(machine)
                        .map(|info| info.connection_id)
                        .unwrap_or_else(Uuid::nil);
                    answering_registry.finish_session_catalog(machine, connection, reply);
                }
            }
        });
        Self {
            client,
            anonymous,
            registry,
            owner,
            conversation,
            execution,
            mode,
            requests,
            answering,
            _dir: dir,
        }
    }

    fn path(&self) -> String {
        format!(
            "/api/v1/conversations/{}/session-catalog",
            self.conversation
        )
    }

    async fn get(&self) -> Value {
        let response = self
            .client
            .send(Method::GET, &self.path(), None, None)
            .await;
        assert_eq!(
            response.status.as_u16(),
            200,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        serde_json::from_slice(&response.body).unwrap()
    }

    fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn request_count(&self) -> usize {
        *self.requests.lock().unwrap()
    }
}

#[tokio::test]
async fn ready_names_empty_busy_and_unavailable_are_distinct() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;

    let ready = fx.get().await;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["skills"], json!([{"name": "Проверка"}]));
    // Ни ключей выбора, ни снимка, ни путей: клиенту просмотра они не нужны.
    assert_eq!(ready.as_object().unwrap().len(), 2);
    assert_eq!(ready["skills"][0].as_object().unwrap().len(), 1);

    fx.set_mode(Mode::Ready(vec![]));
    let empty = fx.get().await;
    assert_eq!(empty["status"], "ready");
    assert_eq!(empty["skills"], json!([]));

    fx.set_mode(Mode::Busy);
    assert_eq!(fx.get().await["status"], "busy");

    fx.set_mode(Mode::Unavailable);
    let unavailable = fx.get().await;
    assert_eq!(unavailable["status"], "unavailable");
    assert_eq!(unavailable["skills"], json!([]));
}

/// Выпускной рубильник закрывает маршрут до воркера: ответ — та же форма
/// `unavailable`, без имён и ручек, с `no-store`. Существующий разговор при
/// этом по-прежнему не 404, а отсутствующий остаётся 404.
#[tokio::test]
async fn released_build_refuses_before_worker_and_keeps_the_contract_shape() {
    let pool = testkit::db().await;
    let fx = Fixture::new_released(pool.clone()).await;

    let response = fx.client.send(Method::GET, &fx.path(), None, None).await;
    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(
        response
            .headers
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body, json!({"status": "unavailable", "skills": []}));
    assert_eq!(body.as_object().unwrap().len(), 2);
    assert_eq!(fx.request_count(), 0);

    let missing = fx
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/session-catalog", Uuid::now_v7()),
            None,
            None,
        )
        .await;
    assert_eq!(missing.status.as_u16(), 404);
    assert_eq!(fx.request_count(), 0);
}

#[tokio::test]
async fn foreign_missing_and_anonymous_conversations_are_refused() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;

    let denied = fx.anonymous.send(Method::GET, &fx.path(), None, None).await;
    assert_ne!(denied.status.as_u16(), 200);

    let missing = fx
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/session-catalog", Uuid::now_v7()),
            None,
            None,
        )
        .await;
    assert_eq!(missing.status.as_u16(), 404);
    assert_eq!(fx.request_count(), 0);

    // Чужой владелец: разговор существует, но не его — тот же 404, воркер молчит.
    let other_owner = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(other_owner)
        .execute(&pool)
        .await
        .unwrap();
    let (_, foreign, _) = seed(&pool, other_owner, "codex", 0, "owner").await;
    let foreign = fx
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{foreign}/session-catalog"),
            None,
            None,
        )
        .await;
    assert_eq!(foreign.status.as_u16(), 404);
    assert_eq!(fx.request_count(), 0);
}

#[tokio::test]
async fn ineligible_conversations_never_reach_the_worker() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;

    // Не Codex.
    let (machine, conversation, _) = seed(&pool, fx.owner, "claude", 0, "owner").await;
    let _lease = fx
        .registry
        .connect_for_tests(machine, &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()]);
    let response = fx
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}/session-catalog"),
            None,
            None,
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.body).unwrap()["status"],
        "unavailable"
    );

    // Наследник (spawn_depth>0) и только-чтение: разговор не основной.
    for (label, spawn_depth, permission_mode, side) in [
        ("spawn_depth", 1, "owner", false),
        ("read_only", 0, "read_only", false),
        ("side", 0, "owner", true),
    ] {
        let (machine, conversation, _) =
            seed(&pool, fx.owner, "codex", spawn_depth, permission_mode).await;
        if side {
            // FK сам на себя: для проверки годится любая существующая строка.
            sqlx::query("update conversations set side_of=id where id=$1")
                .bind(conversation)
                .execute(&pool)
                .await
                .unwrap();
        }
        let _lease = fx
            .registry
            .connect_for_tests(machine, &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()]);
        let response = fx
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{conversation}/session-catalog"),
                None,
                None,
            )
            .await;
        assert_eq!(response.status.as_u16(), 200, "{label}");
        assert_eq!(
            serde_json::from_slice::<Value>(&response.body).unwrap()["status"],
            "unavailable",
            "{label}"
        );
    }
    assert_eq!(fx.request_count(), 0);
}

#[tokio::test]
async fn busy_state_refuses_before_the_request() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;
    sqlx::query(
        "update conversation_derived set activity_state='working', \
         activity_evidence='{\"kind\":\"working\",\"phase\":\"generating\"}' \
         where conversation_id=$1",
    )
    .bind(fx.conversation)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(fx.get().await["status"], "busy");
    assert_eq!(fx.request_count(), 0);
}

#[tokio::test]
async fn lost_execution_and_fence_are_unavailable() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;
    sqlx::query("update executions set state='owner_lost' where id=$1")
        .bind(fx.execution)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(fx.get().await["status"], "unavailable");
    assert_eq!(fx.request_count(), 0);

    sqlx::query("update executions set state='running', retired_reason='rewound' where id=$1")
        .bind(fx.execution)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(fx.get().await["status"], "unavailable");
    assert_eq!(fx.request_count(), 0);
}

#[tokio::test]
async fn dead_process_evidence_and_malformed_queue_reasons_are_unavailable() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;

    // Явно мёртвый процесс при «простое» — не живой чат.
    sqlx::query(
        "update conversation_derived set activity_evidence='{\"kind\":\"idle\",\"process_alive\":false,\"background_work\":null}' \
         where conversation_id=$1",
    )
    .bind(fx.conversation)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(fx.get().await["status"], "unavailable");
    assert_eq!(fx.request_count(), 0);

    sqlx::query(
        "update conversation_derived set activity_evidence='{\"kind\":\"idle\",\"last_turn_at\":null,\"background_work\":null}' \
         where conversation_id=$1",
    )
    .bind(fx.conversation)
    .execute(&pool)
    .await
    .unwrap();

    // Триггер ревизий отклоняет UPDATE с объектом вместо массива пауз.
    let object = json!({"reason":"user_stop"});
    let error = sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(fx.conversation)
        .bind(&object)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("22023")
    );

    // Триггер читает и прежние причины. Для проверки уже повреждённых данных
    // заменяем строку целиком за один запрос, сохраняя остальные поля очереди.
    for (pauses, holds) in [(object, json!([])), (json!([]), json!([1]))] {
        let stored: (Value, Value) = sqlx::query_as(
            "with previous as (
                 delete from queue_state q where conversation_id=$1 returning q as saved
             )
             insert into queue_state
             select (jsonb_populate_record(saved, $2)).* from previous
             returning pause_reasons, hold_reasons",
        )
        .bind(fx.conversation)
        .bind(json!({"pause_reasons": pauses, "hold_reasons": holds}))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored, (pauses, holds));
        assert_eq!(fx.get().await["status"], "unavailable", "{stored:?}");
        assert_eq!(fx.request_count(), 0, "{stored:?}");
    }

    // А вот честная пауза по-прежнему занятость, а не недоступность.
    sqlx::query(
        "update queue_state set pause_reasons='[{\"reason\":\"user_stop\"}]', hold_reasons='[]'
         where conversation_id=$1",
    )
    .bind(fx.conversation)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(fx.get().await["status"], "busy");
    assert_eq!(fx.request_count(), 0);
}

/// Один круг через ворота: запрос уходит воркеру, тест правит БД, ворота открываются.
async fn gated_round(fx: &Fixture, pool: &PgPool, mutate: &str) -> Value {
    let gate = Arc::new(Notify::new());
    fx.set_mode(Mode::Gated(gate.clone(), vec!["Проверка".to_owned()]));
    let before = fx.request_count();
    let client = fx.client.clone();
    let path = fx.path();
    let pending = tokio::spawn(async move { client.send(Method::GET, &path, None, None).await });
    tokio::time::timeout(WAIT, async {
        while fx.request_count() <= before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request reaches the worker");
    sqlx::query(sqlx::AssertSqlSafe(mutate.to_owned()))
        .bind(fx.conversation)
        .bind(fx.execution)
        .execute(pool)
        .await
        .unwrap();
    gate.notify_waiters();
    let response = tokio::time::timeout(WAIT, pending)
        .await
        .expect("request finishes")
        .unwrap();
    assert_eq!(response.status.as_u16(), 200);
    serde_json::from_slice(&response.body).unwrap()
}

#[tokio::test]
async fn settings_thread_and_last_turn_changes_during_the_read_discard_the_reply() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;

    let by_settings = gated_round(
        &fx,
        &pool,
        "update conversations set settings_rev=settings_rev+1 where id=$1",
    )
    .await;
    assert_ne!(by_settings["status"], "ready");
    assert_eq!(by_settings["skills"], json!([]));

    let by_thread = gated_round(
        &fx,
        &pool,
        "update executions set native_conversation_id='thread-2' where id=$2",
    )
    .await;
    assert_ne!(by_thread["status"], "ready");
    assert_eq!(by_thread["skills"], json!([]));

    let by_turn = gated_round(
        &fx,
        &pool,
        "update conversation_derived set activity_evidence='{\"kind\":\"idle\",\"last_turn_at\":\"2026-12-14T00:00:00Z\",\"background_work\":null}' where conversation_id=$1",
    )
    .await;
    assert_ne!(by_turn["status"], "ready");
    assert_eq!(by_turn["skills"], json!([]));
}

#[tokio::test]
async fn concurrent_duplicate_is_busy_and_first_still_answers() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;
    let gate = Arc::new(Notify::new());
    fx.set_mode(Mode::Gated(gate.clone(), vec!["Проверка".to_owned()]));

    let client = fx.client.clone();
    let path = fx.path();
    let first = tokio::spawn(async move { client.send(Method::GET, &path, None, None).await });
    // Первый запрос дошёл до воркера и ждёт ворота.
    tokio::time::timeout(WAIT, async {
        while fx.request_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first request reaches the worker");

    let second = fx.get().await;
    assert_eq!(second["status"], "busy");

    gate.notify_waiters();
    let first = tokio::time::timeout(WAIT, first)
        .await
        .expect("first finishes")
        .unwrap();
    assert_eq!(first.status.as_u16(), 200);
    let body: Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(body["status"], "ready");
}

#[tokio::test]
async fn turn_during_the_read_discards_the_reply() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;
    let gate = Arc::new(Notify::new());
    fx.set_mode(Mode::Gated(gate.clone(), vec!["Проверка".to_owned()]));

    let client = fx.client.clone();
    let path = fx.path();
    let pending = tokio::spawn(async move { client.send(Method::GET, &path, None, None).await });
    tokio::time::timeout(WAIT, async {
        while fx.request_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request reaches the worker");

    // Ход начался и кончился, пока читали: снимок до него уже не покажем.
    sqlx::query(
        "update conversation_derived set activity_since=clock_timestamp()+interval '1 minute' \
         where conversation_id=$1",
    )
    .bind(fx.conversation)
    .execute(&pool)
    .await
    .unwrap();
    gate.notify_waiters();

    let response = tokio::time::timeout(WAIT, pending)
        .await
        .expect("request finishes")
        .unwrap();
    assert_eq!(response.status.as_u16(), 200);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_ne!(body["status"], "ready");
    assert_eq!(body["skills"], json!([]));
}

#[tokio::test]
async fn silent_and_malformed_replies_end_unavailable() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;

    fx.set_mode(Mode::Malformed);
    assert_eq!(fx.get().await["status"], "unavailable");

    fx.set_mode(Mode::Silent);
    assert_eq!(fx.get().await["status"], "unavailable");
}

#[tokio::test]
async fn disconnect_during_the_read_ends_unavailable() {
    let pool = testkit::db().await;
    let fx = Fixture::new(pool.clone()).await;
    let gate = Arc::new(Notify::new());
    fx.set_mode(Mode::Gated(gate.clone(), vec!["Проверка".to_owned()]));

    let client = fx.client.clone();
    let path = fx.path();
    let pending = tokio::spawn(async move { client.send(Method::GET, &path, None, None).await });
    tokio::time::timeout(WAIT, async {
        while fx.request_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request reaches the worker");

    fx.answering.abort();
    let response = tokio::time::timeout(WAIT, pending)
        .await
        .expect("request finishes")
        .unwrap();
    assert_eq!(response.status.as_u16(), 200);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body["status"], "unavailable");
}

#[tokio::test]
async fn pi_ready_names_need_the_pi_capability() {
    let pool = testkit::db().await;
    let fx = Fixture::new_named(
        pool.clone(),
        "pi",
        &[CAPABILITY_SESSION_CATALOG_PI_V1.to_owned()],
    )
    .await;
    let ready = fx.get().await;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["skills"], json!([{"name": "Проверка"}]));
    assert_eq!(fx.request_count(), 1);

    // Соединение только с возможностью Codex: запрос Pi воркеру не уходит,
    // а отсутствие источника не подменяется пустым списком.
    let fx = Fixture::new_named(
        pool,
        "pi",
        &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()],
    )
    .await;
    let denied = fx.get().await;
    assert_eq!(denied["status"], "unavailable");
    assert_eq!(denied["skills"], json!([]));
    assert_eq!(fx.request_count(), 0);
}

#[tokio::test]
async fn opencode_ready_names_need_the_opencode_capability_and_release_seam() {
    let pool = testkit::db().await;
    let fx = Fixture::new_named(
        pool.clone(),
        "opencode",
        &[CAPABILITY_SESSION_CATALOG_OPENCODE_V1.to_owned()],
    )
    .await;
    let ready = fx.get().await;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["skills"], json!([{"name": "Проверка"}]));
    assert_eq!(fx.request_count(), 1);

    let fx = Fixture::new_named(
        pool.clone(),
        "opencode",
        &[CAPABILITY_SESSION_CATALOG_PI_V1.to_owned()],
    )
    .await;
    let denied = fx.get().await;
    assert_eq!(denied["status"], "unavailable");
    assert_eq!(denied["skills"], json!([]));
    assert_eq!(fx.request_count(), 0);

    let fx = Fixture::new_named(
        pool.clone(),
        "opencode",
        &[CAPABILITY_SESSION_CATALOG_OPENCODE_V1.to_owned()],
    )
    .await;
    fx.set_mode(Mode::WrongKind);
    let wrong_kind = fx.get().await;
    assert_eq!(wrong_kind["status"], "unavailable");
    assert_eq!(wrong_kind["skills"], json!([]));

    let fx = Fixture::build(
        pool.clone(),
        "opencode",
        &[CAPABILITY_SESSION_CATALOG_OPENCODE_V1.to_owned()],
        false,
    )
    .await;
    let released = fx.get().await;
    assert_eq!(released["status"], "unavailable");
    assert_eq!(released["skills"], json!([]));
    assert_eq!(fx.request_count(), 0);
}

#[tokio::test]
async fn opencode_ineligible_chats_never_reach_the_worker() {
    let pool = testkit::db().await;
    let fx = Fixture::new_named(
        pool.clone(),
        "opencode",
        &[CAPABILITY_SESSION_CATALOG_OPENCODE_V1.to_owned()],
    )
    .await;
    for (label, spawn_depth, permission_mode, side) in [
        ("spawn_depth", 1, "owner", false),
        ("read_only", 0, "read_only", false),
        ("side", 0, "owner", true),
    ] {
        let (machine, conversation, _) =
            seed(&pool, fx.owner, "opencode", spawn_depth, permission_mode).await;
        if side {
            sqlx::query("update conversations set side_of=id where id=$1")
                .bind(conversation)
                .execute(&pool)
                .await
                .unwrap();
        }
        let _lease = fx.registry.connect_for_tests(
            machine,
            &[CAPABILITY_SESSION_CATALOG_OPENCODE_V1.to_owned()],
        );
        let response = fx
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{conversation}/session-catalog"),
                None,
                None,
            )
            .await;
        assert_eq!(response.status.as_u16(), 200, "{label}");
        assert_eq!(
            serde_json::from_slice::<Value>(&response.body).unwrap()["status"],
            "unavailable",
            "{label}"
        );
    }
    assert_eq!(fx.request_count(), 0);
}
