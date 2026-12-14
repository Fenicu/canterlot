//! Подсказка следующего сообщения в основном ответе через HTTP: проекция закрытого
//! ответа, живая привязка к пустому полю и явная подстановка. Ход собирается настоящими
//! запуском, отправкой из композера, выдачей и типизированными фактами SJ.

use axum::http::Method;
use canterlot_hub::{
    delivery::{
        control::continue_queue,
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{InputReceipt, apply_input_receipt},
    },
    executions,
    http::{self, AppState},
    model::ExecutionState,
    testkit::{self, TestClient, TestResponse},
};
use canterlot_proto::worker::v1::{
    BlockFinal, BlockStarted, JournalOpened, JournalRecord, JournalRecords, RecordBody, RunEnd,
    RunFinished, record_body::Body,
};
use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::inline::{
    CompletedTurn, complete_owner_turn, complete_owner_turn_final_after_finish,
};

struct App {
    pool: PgPool,
    router: axum::Router,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    _dir: tempfile::TempDir,
}

impl App {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'test')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        testkit::seed_catalog(&pool, machine).await;
        let conversation = testkit::seed_conversation(&pool, owner, machine).await;
        let router = http::router(AppState::new(deps));
        let client = TestClient::in_process(router.clone()).as_owner();
        Self {
            pool,
            router,
            client,
            owner,
            machine,
            conversation,
            _dir: dir,
        }
    }

    fn device(&self) -> TestClient {
        TestClient::in_process(self.router.clone()).as_owner()
    }

    async fn new_conversation(&self) -> Uuid {
        testkit::seed_conversation(&self.pool, self.owner, self.machine).await
    }

    async fn complete_in(&self, conversation: Uuid, reply: &str) -> CompletedTurn {
        complete_owner_turn(
            &self.pool,
            &self.client,
            self.owner,
            self.machine,
            conversation,
            "pi",
            "Вопрос владельца",
            reply,
        )
        .await
    }

    async fn complete(&self, reply: &str) -> CompletedTurn {
        self.complete_in(self.conversation, reply).await
    }

    async fn complete_final_after_finish(&self, reply: &str) -> CompletedTurn {
        complete_owner_turn_final_after_finish(
            &self.pool,
            &self.client,
            self.owner,
            self.machine,
            self.conversation,
            "pi",
            "Вопрос владельца",
            reply,
        )
        .await
    }

    async fn get_in(&self, conversation: Uuid, block: Uuid, revision: i64) -> TestResponse {
        self.client
            .send(
                Method::GET,
                &format!(
                    "/api/v1/conversations/{conversation}/inline-suggestion?block_id={block}&revision={revision}"
                ),
                None,
                None,
            )
            .await
    }

    async fn get(&self, block: Uuid, revision: i64) -> TestResponse {
        self.get_in(self.conversation, block, revision).await
    }

    async fn insert_in(
        &self,
        conversation: Uuid,
        client: &TestClient,
        key: &str,
        body: Value,
    ) -> TestResponse {
        client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{conversation}/inline-suggestion"),
                Some(key),
                Some(body),
            )
            .await
    }

    async fn insert(&self, client: &TestClient, key: &str, body: Value) -> TestResponse {
        self.insert_in(self.conversation, client, key, body).await
    }

    async fn block_revision(&self, block: Uuid) -> i64 {
        sqlx::query_scalar("select rev from blocks where block_id=$1")
            .bind(block)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn draft(&self) -> Option<String> {
        self.draft_in(self.conversation).await
    }

    async fn draft_in(&self, conversation: Uuid) -> Option<String> {
        sqlx::query_scalar("select text from composer_drafts where conversation_id=$1")
            .bind(conversation)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    async fn draft_events(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload from events where scope=$1 and kind='draft_changed' order by scope_seq",
        )
        .bind(format!("conversation:{}", self.conversation))
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn consent_events(&self) -> Vec<(String, Value)> {
        sqlx::query_as(
            "select scope, payload from events
              where kind='suggestion_consent_changed' and scope=$1 order by scope_seq",
        )
        .bind(format!("owner:{}:conversations", self.owner))
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn put_consent(&self, key: &str, body: Value) -> TestResponse {
        self.client
            .send(
                Method::PUT,
                "/api/v1/suggestion-consent/pi",
                Some(key),
                Some(body),
            )
            .await
    }

    async fn put_draft(&self, client: &TestClient, text: &str, base: i64) -> Value {
        let response = client
            .send(
                Method::PUT,
                &format!("/api/v1/conversations/{}/draft", self.conversation),
                Some(&Uuid::now_v7().to_string()),
                Some(json!({"text": text, "base_revision": base, "device_id": "desktop"})),
            )
            .await;
        assert_eq!(response.status.as_u16(), 200);
        response.json()
    }

    async fn send_input(&self, text: &str) {
        self.send_input_in(self.conversation, text).await;
    }

    async fn send_input_in(&self, conversation: Uuid, text: &str) {
        let response = self
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{conversation}/inputs"),
                Some(&Uuid::now_v7().to_string()),
                Some(json!({"content":[{"type":"text","text":text}]})),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            201,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
    }
}

fn insert_body(turn: &CompletedTurn, view: &Value) -> Value {
    let insert = &view["insert"];
    assert!(!insert.is_null(), "live binding: {view}");
    json!({
        "block_id": turn.block_id,
        "block_revision": view["revision"],
        "execution_id": turn.execution_id,
        "execution_generation": turn.generation,
        "input_command_id": turn.command_id,
        "input_id": turn.input_id,
        "consent_revision": turn.consent_revision,
        "empty_revision": insert["empty_revision"],
        "binding": insert["binding"],
        "device_id": "phone",
    })
}

fn error_code(response: &TestResponse) -> String {
    response.json::<Value>()["error"]["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

const REPLY: &str = "Ответ модели.\n\n⟦next: Продолжить с тестом.⟧";
const SUGGESTION: &str = "Продолжить с тестом.";

fn batch(journal: Uuid, bodies: Vec<Body>) -> JournalRecords {
    JournalRecords {
        journal_id: journal.to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| JournalRecord {
                seq: index as u64 + 1,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

async fn ingest(app: &App, bodies: Vec<Body>) {
    let records = batch(Uuid::now_v7(), bodies);
    canterlot_hub::ingest::Ingest::new(app.pool.clone())
        .apply_batch(
            app.machine,
            sha2::Sha256::digest(app.machine.as_bytes()).as_slice(),
            canterlot_hub::ingest::JournalKind::Sj,
            &records,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn projection_and_insert_use_the_stored_text_once() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;

    let response = app.get(turn.block_id, revision).await;
    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(
        response.headers["cache-control"].to_str().unwrap(),
        "no-store"
    );
    let view: Value = response.json();
    assert_eq!(view["block_id"], json!(turn.block_id));
    assert_eq!(view["revision"], revision);
    assert_eq!(view["suggestion"]["text"], SUGGESTION);
    assert_eq!(
        view["suggestion"]["source"]["execution_id"],
        json!(turn.execution_id)
    );
    assert_eq!(
        view["suggestion"]["source"]["input_command_id"],
        json!(turn.command_id)
    );
    assert_eq!(
        view["suggestion"]["source"]["input_id"],
        json!(turn.input_id)
    );
    assert_eq!(
        view["suggestion"]["source"]["consent_revision"],
        turn.consent_revision
    );
    let start = view["suggestion"]["start"].as_i64().unwrap() as usize;
    let end = view["suggestion"]["end"].as_i64().unwrap() as usize;
    assert_eq!(&REPLY[start..end], SUGGESTION);
    assert_eq!(view["insert"]["binding"].as_str().unwrap().len(), 64);
    assert!(view["insert"]["empty_revision"].as_i64().unwrap() >= 0);

    let body = insert_body(&turn, &view);
    let key = "inline-once";
    let first = app.insert(&app.client, key, body.clone()).await;
    assert_eq!(
        first.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let inserted: Value = first.json();
    assert!(inserted.get("text").is_none());
    assert_eq!(inserted["source"]["block_id"], json!(turn.block_id));
    let body_text = String::from_utf8_lossy(&first.body);
    assert!(!body_text.contains(SUGGESTION), "{body_text}");
    assert_eq!(app.draft().await.as_deref(), Some(SUGGESTION));
    let events = app.draft_events().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["device_id"], "phone");
    assert_eq!(events[0]["text"], SUGGESTION);
    assert_eq!(events[0]["attachment_ids"], json!([]));

    // В ключе идемпотентности тоже нет текста черновика.
    let stored: Value =
        sqlx::query_scalar("select response from idempotency_keys where owner_id=$1 and key=$2")
            .bind(app.owner)
            .bind(key)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(!stored.to_string().contains(SUGGESTION), "{stored}");

    // Повтор ключа не пишет второй раз и возвращает тот же ответ.
    let replay = app.insert(&app.client, key, body.clone()).await;
    assert_eq!(replay.status, first.status);
    assert_eq!(replay.body, first.body);
    assert_eq!(app.draft_events().await.len(), 1);

    // Тот же ключ и то же тело на пути другого разговора не повторяют ответ A.
    let other = app.new_conversation().await;
    let cross = app.insert_in(other, &app.client, key, body.clone()).await;
    assert_eq!(cross.status.as_u16(), 409);
    assert_eq!(error_code(&cross), "idempotency_conflict");
    assert!(app.draft_in(other).await.is_none());
    assert_eq!(app.draft().await.as_deref(), Some(SUGGESTION));

    // Другое тело с тем же ключом — конфликт до любых проверок.
    let mut changed = body;
    changed["binding"] = json!("0".repeat(64));
    let conflict = app.insert(&app.client, key, changed).await;
    assert_eq!(conflict.status.as_u16(), 409);
    assert_eq!(error_code(&conflict), "idempotency_conflict");

    // Занятое поле больше не даёт живой привязки, история остаётся.
    let occupied: Value = app.get(turn.block_id, revision).await.json();
    assert!(occupied["suggestion"]["text"] == SUGGESTION);
    assert!(occupied["insert"].is_null());

    // Другое устройство видит обычный общий черновик.
    let draft: Value = app
        .device()
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/draft", app.conversation),
            None,
            None,
        )
        .await
        .json();
    assert_eq!(draft["text"], SUGGESTION);

    // Устаревшая ревизия блока — пустая проекция, но не ошибка.
    let stale: Value = app.get(turn.block_id, revision - 1).await.json();
    assert!(stale["suggestion"].is_null());
    assert!(stale["insert"].is_null());
}

#[tokio::test]
async fn historical_projection_survives_consent_change_but_insert_does_not() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    let body = insert_body(&turn, &view);

    let disabled = app
        .put_consent(
            "consent-off",
            json!({"enabled":false,"expected_revision":turn.consent_revision}),
        )
        .await;
    assert_eq!(disabled.status.as_u16(), 200);
    let after: Value = app.get(turn.block_id, revision).await.json();
    assert_eq!(after["suggestion"]["text"], SUGGESTION);
    assert!(after["insert"].is_null());
    let refused = app.insert(&app.client, "insert-after-off", body).await;
    assert_eq!(refused.status.as_u16(), 409);
    assert_eq!(error_code(&refused), "invalid_state");
    assert!(app.draft().await.is_none());
    assert!(app.draft_events().await.is_empty());

    let events = app.consent_events().await;
    assert_eq!(events.len(), 1);
    assert!(events[0].0.starts_with("owner:"));
    assert_eq!(events[0].1["harness"], "pi");
    assert_eq!(events[0].1["enabled"], false);
    assert!(events[0].1.get("text").is_none());

    let enabled = app
        .put_consent(
            "consent-on",
            json!({"enabled":true,"expected_revision":turn.consent_revision + 1,"notice_version":2}),
        )
        .await;
    assert_eq!(enabled.status.as_u16(), 200);
    let new_revision = turn.consent_revision + 2;
    assert_eq!(enabled.json::<Value>()["revision"], new_revision);
    // Новое согласие не оживляет подтверждение старого блока.
    let still: Value = app.get(turn.block_id, revision).await.json();
    assert!(still["suggestion"]["text"] == SUGGESTION);
    assert!(still["insert"].is_null());
    let refused = app
        .insert(
            &app.client,
            "insert-after-on",
            json!({
                "block_id": turn.block_id,
                "block_revision": revision,
                "execution_id": turn.execution_id,
                "execution_generation": turn.generation,
                "input_command_id": turn.command_id,
                "input_id": turn.input_id,
                "consent_revision": new_revision,
                "empty_revision": 0,
                "binding": "0".repeat(64),
            }),
        )
        .await;
    assert_eq!(refused.status.as_u16(), 409);
    assert_eq!(error_code(&refused), "invalid_state");
}

#[tokio::test]
async fn create_and_clear_advances_the_fence_and_only_a_fresh_binding_works() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    let old_body = insert_body(&turn, &view);

    let desktop = app.device();
    let created = app.put_draft(&desktop, "с компьютера", 0).await;
    let cleared = app
        .put_draft(&desktop, "", created["revision"].as_i64().unwrap())
        .await;
    assert!(cleared["revision"].as_i64().unwrap() > created["revision"].as_i64().unwrap());
    assert!(app.draft().await.is_none());
    let before = app.draft_events().await.len();

    let stale = app.insert(&app.client, "insert-aba", old_body).await;
    assert_eq!(stale.status.as_u16(), 409);
    assert_eq!(error_code(&stale), "invalid_state");
    assert!(app.draft().await.is_none());
    assert_eq!(app.draft_events().await.len(), before);

    let fresh: Value = app.get(turn.block_id, revision).await.json();
    assert!(!fresh["insert"].is_null());
    assert_ne!(
        fresh["insert"]["empty_revision"],
        view["insert"]["empty_revision"]
    );
    let fresh_body = insert_body(&turn, &fresh);
    let inserted = app.insert(&app.client, "insert-fresh", fresh_body).await;
    assert_eq!(inserted.status.as_u16(), 200);
    assert_eq!(app.draft().await.as_deref(), Some(SUGGESTION));
}

#[tokio::test]
async fn a_newer_input_removes_the_live_binding() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    let body = insert_body(&turn, &view);

    app.send_input("Следующее сообщение").await;
    let after: Value = app.get(turn.block_id, revision).await.json();
    assert_eq!(after["suggestion"]["text"], SUGGESTION);
    assert!(after["insert"].is_null());
    let refused = app.insert(&app.client, "insert-newer", body).await;
    assert_eq!(refused.status.as_u16(), 409);
    assert_eq!(error_code(&refused), "invalid_state");
    assert!(app.draft().await.is_none());
}

#[tokio::test]
async fn simultaneous_devices_insert_exactly_one_draft() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    let body = insert_body(&turn, &view);
    let left = app.device();
    let right = app.device();
    let (first, second) = tokio::join!(
        app.insert(&left, "insert-left", body.clone()),
        app.insert(&right, "insert-right", body),
    );
    let mut statuses = [first.status.as_u16(), second.status.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "one winner");
    assert_eq!(app.draft().await.as_deref(), Some(SUGGESTION));
    assert_eq!(app.draft_events().await.len(), 1);
}

#[tokio::test]
async fn owner_mismatch_stale_revisions_and_bad_bodies_fail_closed() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    let body = insert_body(&turn, &view);

    // Чужой разговор и чужой блок того же владельца — 404.
    let other = testkit::seed_conversation(&app.pool, app.owner, app.machine).await;
    let foreign = app
        .client
        .send(
            Method::GET,
            &format!(
                "/api/v1/conversations/{other}/inline-suggestion?block_id={}&revision={revision}",
                turn.block_id
            ),
            None,
            None,
        )
        .await;
    assert_eq!(foreign.status.as_u16(), 404);
    let foreign_post = app
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{other}/inline-suggestion"),
            Some("foreign-post"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(foreign_post.status.as_u16(), 404);

    // Позиционный массив с теми же значениями не подменяет объект.
    let array = json!([
        turn.block_id,
        revision,
        turn.execution_id,
        turn.generation,
        turn.command_id,
        turn.input_id,
        turn.consent_revision,
        view["insert"]["empty_revision"],
        view["insert"]["binding"],
        "phone"
    ]);
    let positional = app
        .client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{}/inline-suggestion",
                app.conversation
            ),
            Some("positional-body"),
            Some(array),
        )
        .await;
    assert_eq!(positional.status.as_u16(), 400);
    assert_eq!(error_code(&positional), "invalid_request");

    // Лишнее поле в закрытой форме.
    let mut extra = body.clone();
    extra["text"] = json!("Вставить это");
    let invalid = app.insert(&app.client, "extra-field", extra).await;
    assert_eq!(invalid.status.as_u16(), 400);
    assert_eq!(error_code(&invalid), "invalid_request");

    // Неверная привязка и неверная ревизия — отказ без записи.
    for (key, mutate) in [("bad-binding", 0), ("bad-revision", 1)] {
        let mut changed = body.clone();
        if mutate == 0 {
            changed["binding"] = json!("0".repeat(64));
        } else {
            changed["block_revision"] = json!(revision + 1);
        }
        let refused = app.insert(&app.client, key, changed).await;
        assert_eq!(refused.status.as_u16(), 409, "{key}");
        assert_eq!(error_code(&refused), "invalid_state");
    }
    // Управляющий символ в имени устройства — негодная форма.
    let mut bad_device = body;
    bad_device["device_id"] = json!("ph\u{7}one");
    let refused = app.insert(&app.client, "bad-device", bad_device).await;
    assert_eq!(refused.status.as_u16(), 400);
    assert!(app.draft().await.is_none());
    assert!(app.draft_events().await.is_empty());
}

#[tokio::test]
async fn ineligible_provenance_and_markers_are_not_projected() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;

    let markers = app.new_conversation().await;
    let two_markers = app
        .complete_in(markers, "Ответ.\n\n⟦next: Первая.⟧\n\n⟦next: Вторая.⟧")
        .await;
    let revision = app.block_revision(two_markers.block_id).await;
    let none: Value = app
        .get_in(markers, two_markers.block_id, revision)
        .await
        .json();
    assert!(none["suggestion"].is_null());

    let fenced_conversation = app.new_conversation().await;
    let fenced = app
        .complete_in(fenced_conversation, "Ответ.\n\n~~~\nкод\n\n⟦next: В коде.⟧")
        .await;
    let revision = app.block_revision(fenced.block_id).await;
    let none: Value = app
        .get_in(fenced_conversation, fenced.block_id, revision)
        .await
        .json();
    assert!(none["suggestion"].is_null());

    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;

    // Сломанная контрольная сумма закрытого блока не даёт проекции.
    sqlx::query("update blocks set checksum='bad' where block_id=$1")
        .bind(turn.block_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let none: Value = app.get(turn.block_id, revision).await.json();
    assert!(none["suggestion"].is_null());

    // Claude и откат источника отсекаются, даже если строка блока цела.
    sqlx::query("update blocks set checksum=$2 where block_id=$1")
        .bind(turn.block_id)
        .bind(canterlot_hub::blocks::checksum(REPLY))
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("update conversations set harness='claude_code' where id=$1")
        .bind(app.conversation)
        .execute(&app.pool)
        .await
        .unwrap();
    let none: Value = app.get(turn.block_id, revision).await.json();
    assert!(none["suggestion"].is_null());
    sqlx::query("update conversations set harness='pi' where id=$1")
        .bind(app.conversation)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("update executions set retired_reason='rewound' where id=$1")
        .bind(turn.execution_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let none: Value = app.get(turn.block_id, revision).await.json();
    assert!(none["suggestion"].is_null());
}

#[tokio::test]
async fn adopted_finish_and_post_finish_block_are_not_projected() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    assert_eq!(view["suggestion"]["text"], SUGGESTION);

    // Приписанный запуск добавляет второй конец к той же команде: прежняя проекция
    // больше не доказательство одного завершённого хода.
    let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
    ingest(
        &app,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: turn.execution_id.to_string(),
                generation: turn.generation as u64,
                supervisor_protocol_version: 1,
            }),
            Body::RunFinished(RunFinished {
                execution_id: turn.execution_id.to_string(),
                input_command_id: turn.command_id.to_string(),
                duration_ms: 1000,
                machine_time_ms: now_ms,
                end: RunEnd::Completed as i32,
                adopted: true,
                ..Default::default()
            }),
        ],
    )
    .await;
    let none: Value = app.get(turn.block_id, revision).await.json();
    assert!(none["suggestion"].is_null());
    assert!(none["insert"].is_null());

    let conversation = app.new_conversation().await;
    let second = app.complete_in(conversation, REPLY).await;
    let second_revision = app.block_revision(second.block_id).await;
    let before: Value = app
        .get_in(conversation, second.block_id, second_revision)
        .await
        .json();
    assert_eq!(before["suggestion"]["text"], SUGGESTION);

    // Блок, закрытый после настоящего конца хода, не становится ответом.
    let late = Uuid::now_v7();
    ingest(
        &app,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: second.execution_id.to_string(),
                generation: second.generation as u64,
                supervisor_protocol_version: 1,
            }),
            Body::BlockStarted(BlockStarted {
                block_id: late.to_string(),
                rev: 0,
                kind: "text".into(),
                input_command_id: second.command_id.to_string(),
                agent: "main".into(),
                model: "demo".into(),
                main_assistant_text: true,
                inline_suggestion_revision: second.consent_revision as u64,
                ..Default::default()
            }),
            Body::BlockFinal(BlockFinal {
                block_id: late.to_string(),
                rev: 1,
                text: REPLY.into(),
                checksum: canterlot_hub::blocks::checksum(REPLY),
                text_omitted: false,
                ..Default::default()
            }),
        ],
    )
    .await;
    let none: Value = app.get_in(conversation, late, 1).await.json();
    assert!(none["suggestion"].is_null());
    let none: Value = app
        .get_in(conversation, second.block_id, second_revision)
        .await
        .json();
    assert!(none["suggestion"].is_null());
}

#[tokio::test]
async fn waiting_input_removes_the_live_binding_even_with_a_lower_sequence() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    let body = insert_body(&turn, &view);

    // Источник получает номер 2, а ожидающий ввод — номер 1: max(input_seq) его не видит.
    sqlx::query("update inputs set input_seq=2 where id=$1")
        .bind(turn.input_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}','held')",
    )
    .bind(command)
    .bind(app.machine)
    .bind(app.conversation)
    .execute(&app.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,
                            state,command_id,received_at)
         values($1,$2,$3,1,$4,'[]','queued',$5,clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(app.conversation)
    .bind(app.owner)
    .bind(Uuid::now_v7().to_string())
    .bind(command)
    .execute(&app.pool)
    .await
    .unwrap();

    let after: Value = app.get(turn.block_id, revision).await.json();
    assert!(after["suggestion"]["text"] == SUGGESTION);
    assert!(after["insert"].is_null());
    let refused = app.insert(&app.client, "insert-waiting", body).await;
    assert_eq!(refused.status.as_u16(), 409);
    assert_eq!(error_code(&refused), "invalid_state");
    assert!(app.draft().await.is_none());
}

#[tokio::test]
async fn missing_or_changed_run_state_is_not_projected() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let view: Value = app.get(turn.block_id, revision).await.json();
    assert_eq!(view["suggestion"]["text"], SUGGESTION);

    sqlx::query("update runs set outcome='interrupted' where input_command_id=$1")
        .bind(turn.command_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let changed: Value = app.get(turn.block_id, revision).await.json();
    assert!(changed["suggestion"].is_null());

    sqlx::query("delete from runs where input_command_id=$1")
        .bind(turn.command_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let missing: Value = app.get(turn.block_id, revision).await.json();
    assert!(missing["suggestion"].is_null());
}

#[tokio::test]
async fn a_marker_inside_a_streaming_block_is_not_a_projection() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let turn = app.complete(REPLY).await;
    let revision = app.block_revision(turn.block_id).await;
    let streaming = Uuid::now_v7();
    let journal = Uuid::now_v7();
    let body = canterlot_proto::worker::v1::record_body::Body::BlockStarted(BlockStarted {
        block_id: streaming.to_string(),
        rev: 0,
        kind: "text".into(),
        input_command_id: turn.command_id.to_string(),
        agent: "main".into(),
        model: "demo".into(),
        main_assistant_text: true,
        inline_suggestion_revision: turn.consent_revision as u64,
        ..Default::default()
    });
    let records = canterlot_proto::worker::v1::JournalRecords {
        journal_id: journal.to_string(),
        records: vec![
            canterlot_proto::worker::v1::JournalRecord {
                seq: 1,
                body: Some(canterlot_proto::worker::v1::RecordBody {
                    body: Some(
                        canterlot_proto::worker::v1::record_body::Body::JournalOpened(
                            JournalOpened {
                                execution_id: turn.execution_id.to_string(),
                                generation: turn.generation as u64,
                                supervisor_protocol_version: 1,
                            },
                        ),
                    ),
                }),
            },
            canterlot_proto::worker::v1::JournalRecord {
                seq: 2,
                body: Some(canterlot_proto::worker::v1::RecordBody { body: Some(body) }),
            },
        ],
    };
    let digest = sha2::Sha256::digest(app.machine.as_bytes());
    canterlot_hub::ingest::Ingest::new(app.pool.clone())
        .apply_batch(
            app.machine,
            digest.as_slice(),
            canterlot_hub::ingest::JournalKind::Sj,
            &records,
        )
        .await
        .unwrap();
    let none: Value = app.get(streaming, 0).await.json();
    assert!(none["suggestion"].is_null());
    // Закрытый ответ по-прежнему виден.
    let view: Value = app.get(turn.block_id, revision).await.json();
    assert_eq!(view["suggestion"]["text"], SUGGESTION);
}

#[tokio::test]
async fn block_finalized_after_run_finished_is_not_a_suggestion() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;

    // Блок начался до конца хода, а закрылся после: обычной проверки created_seq мало.
    let late = app.complete_final_after_finish(REPLY).await;
    let late_revision = app.block_revision(late.block_id).await;
    let state: String = sqlx::query_scalar("select state from blocks where block_id=$1")
        .bind(late.block_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(state, "final");
    let stored: Option<i64> =
        sqlx::query_scalar("select inline_suggestion_revision from blocks where block_id=$1")
            .bind(late.block_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(
        stored, None,
        "конец хода снимает право на подсказку у незакрытого блока"
    );
    let none: Value = app.get(late.block_id, late_revision).await.json();
    assert!(none["suggestion"].is_null());
    assert!(none["insert"].is_null());

    // Повтор того же финала закрытый блок не меняет и подсказку не воскрешает.
    ingest(
        &app,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: late.execution_id.to_string(),
                generation: late.generation as u64,
                supervisor_protocol_version: 1,
            }),
            Body::BlockFinal(BlockFinal {
                block_id: late.block_id.to_string(),
                rev: 1,
                text: REPLY.into(),
                checksum: canterlot_hub::blocks::checksum(REPLY),
                text_omitted: false,
                ..Default::default()
            }),
        ],
    )
    .await;
    let stored: Option<i64> =
        sqlx::query_scalar("select inline_suggestion_revision from blocks where block_id=$1")
            .bind(late.block_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    let none: Value = app.get(late.block_id, late_revision).await.json();
    assert!(none["suggestion"].is_null());

    // Контроль: закрытый до конца хода блок жив, а повторный конец хода его не трогает.
    let normal_conversation = app.new_conversation().await;
    let normal = app.complete_in(normal_conversation, REPLY).await;
    let normal_revision = app.block_revision(normal.block_id).await;
    let before: Value = app
        .get_in(normal_conversation, normal.block_id, normal_revision)
        .await
        .json();
    assert_eq!(before["suggestion"]["text"], SUGGESTION);
    let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
    ingest(
        &app,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: normal.execution_id.to_string(),
                generation: normal.generation as u64,
                supervisor_protocol_version: 1,
            }),
            Body::RunFinished(RunFinished {
                execution_id: normal.execution_id.to_string(),
                input_command_id: normal.command_id.to_string(),
                duration_ms: 1000,
                machine_time_ms: now_ms,
                end: RunEnd::Completed as i32,
                ..Default::default()
            }),
        ],
    )
    .await;
    let stored: Option<i64> =
        sqlx::query_scalar("select inline_suggestion_revision from blocks where block_id=$1")
            .bind(normal.block_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(normal.consent_revision));
    let after: Value = app
        .get_in(normal_conversation, normal.block_id, normal_revision)
        .await
        .json();
    assert_eq!(after["suggestion"]["text"], SUGGESTION);
}

/// Прямая выдача с неподтверждённым приёмом: настоящая отправка, выдача и
/// квитанции, затем явное продолжение владельцем снимает только паузу.
async fn make_direct_uncertain(app: &App, conversation: Uuid) -> (Uuid, Uuid) {
    app.send_input_in(conversation, "неподтверждённый").await;
    let (input_id, command_id, attempt) = match dispatch_next(
        &app.pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    {
        DispatchOutcome::Dispatched {
            input_id,
            command_id,
            attempt,
            ..
        } => (input_id, command_id, attempt),
        other => panic!("uncertain input must be dispatched: {other:?}"),
    };
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(&app.pool, command_id, attempt, receipt, Uuid::now_v7())
            .await
            .unwrap();
    }
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(state, "acceptance_unconfirmed");
    continue_queue(
        &app.pool,
        app.owner,
        conversation,
        &format!("resume-{}", Uuid::now_v7()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    sqlx::query(
        "update commands set completed_at=clock_timestamp()-interval '3 hours' where id=$1",
    )
    .bind(command_id)
    .execute(&app.pool)
    .await
    .unwrap();
    (input_id, command_id)
}

/// Форма с доказанной историей: обычный ход, неподтверждение прямой выдачи на
/// том же старом поколении, его остановка, затем обычный принятый и завершённый
/// ход на новом живом поколении с той же родной сессией.
async fn qualified_historic_shape(app: &App) -> (Uuid, CompletedTurn, Uuid, Uuid) {
    let conversation = app.new_conversation().await;
    let first = app.complete_in(conversation, "Первый ответ.").await;
    let native = format!("native-{}", first.execution_id);
    sqlx::query("update executions set native_conversation_id=$2 where id=$1")
        .bind(first.execution_id)
        .bind(&native)
        .execute(&app.pool)
        .await
        .unwrap();
    let (uncertain_input, uncertain_command) = make_direct_uncertain(app, conversation).await;
    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Stopped, Some("user_stop")),
    ] {
        executions::set_state(
            &app.pool,
            first.execution_id,
            state,
            outcome,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
    let later = app.complete_in(conversation, REPLY).await;
    sqlx::query("update executions set native_conversation_id=$2 where id=$1")
        .bind(later.execution_id)
        .bind(&native)
        .execute(&app.pool)
        .await
        .unwrap();
    let pauses: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(pauses, json!([]), "no active delivery pause remains");
    (conversation, later, uncertain_input, uncertain_command)
}

async fn uncertain_facts(
    app: &App,
    input: Uuid,
    command: Uuid,
) -> (String, String, Option<String>, i32, i64) {
    let row: (String, String, Option<String>, i32) = sqlx::query_as(
        "select i.state, c.delivery_state, c.last_status, c.dispatch_attempt
           from inputs i join commands c on c.id=$2 where i.id=$1",
    )
    .bind(input)
    .bind(command)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    // completed_at входит в снимок: он не должен сдвигаться подстановкой.
    let completed_at: i64 = sqlx::query_scalar(
        "select extract(epoch from completed_at)::bigint from commands where id=$1",
    )
    .bind(command)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    (row.0, row.1, row.2, row.3, completed_at)
}

#[tokio::test]
async fn qualified_historic_uncertainty_keeps_the_live_binding() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;
    let (conversation, later, uncertain_input, uncertain_command) =
        qualified_historic_shape(&app).await;
    let revision = app.block_revision(later.block_id).await;
    let before = uncertain_facts(&app, uncertain_input, uncertain_command).await;
    assert_eq!(
        (
            before.0.as_str(),
            before.1.as_str(),
            before.2.as_deref(),
            before.3
        ),
        (
            "acceptance_unconfirmed",
            "completed",
            Some("acceptance_undetermined"),
            1
        )
    );
    let commands_before: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&app.pool)
            .await
            .unwrap();

    let response = app.get_in(conversation, later.block_id, revision).await;
    assert_eq!(response.status.as_u16(), 200);
    let view: Value = response.json();
    assert_eq!(view["suggestion"]["text"], SUGGESTION);
    let body = insert_body(&later, &view);
    let inserted = app
        .insert_in(conversation, &app.client, "insert-historic", body)
        .await;
    assert_eq!(
        inserted.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&inserted.body)
    );
    assert_eq!(
        app.draft_in(conversation).await.as_deref(),
        Some(SUGGESTION)
    );
    assert_eq!(
        uncertain_facts(&app, uncertain_input, uncertain_command).await,
        before,
        "the historic uncertain input and its receipt stay untouched"
    );
    let commands_after: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(
        commands_after, commands_before,
        "no delivery or retry was issued"
    );
}

#[tokio::test]
async fn unqualified_uncertainty_and_active_pause_block_the_live_binding() {
    let pool = canterlot_hub::testkit::db().await;
    let app = App::new(pool).await;

    // Та же живая форма, но чужая нативная сессия: доказательства истории нет.
    let (other_native_conv, other_native, _, _) = qualified_historic_shape(&app).await;
    sqlx::query("update executions set native_conversation_id='native-other' where id=$1")
        .bind(other_native.execution_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let other_revision = app.block_revision(other_native.block_id).await;
    let view: Value = app
        .get_in(other_native_conv, other_native.block_id, other_revision)
        .await
        .json();
    assert_eq!(view["suggestion"]["text"], SUGGESTION);
    assert!(view["insert"].is_null(), "other native session: {view}");
    assert!(app.draft_in(other_native_conv).await.is_none());

    // Неподтверждение на нынешнем поколении: позже принятого хода ещё нет.
    let current_conv = app.new_conversation().await;
    let current = app.complete_in(current_conv, REPLY).await;
    sqlx::query("update executions set native_conversation_id=$2 where id=$1")
        .bind(current.execution_id)
        .bind(format!("native-{}", current.execution_id))
        .execute(&app.pool)
        .await
        .unwrap();
    make_direct_uncertain(&app, current_conv).await;
    let current_revision = app.block_revision(current.block_id).await;
    let view: Value = app
        .get_in(current_conv, current.block_id, current_revision)
        .await
        .json();
    assert_eq!(view["suggestion"]["text"], SUGGESTION);
    assert!(
        view["insert"].is_null(),
        "same generation uncertainty: {view}"
    );
    assert!(app.draft_in(current_conv).await.is_none());

    // Доказанная история, но снова активная пауза неподтверждённой доставки.
    let (paused_conv, paused, uncertain_input, _) = qualified_historic_shape(&app).await;
    let paused_revision = app.block_revision(paused.block_id).await;
    let view: Value = app
        .get_in(paused_conv, paused.block_id, paused_revision)
        .await
        .json();
    let body = insert_body(&paused, &view);
    sqlx::query(
        "update queue_state set pause_reasons = pause_reasons ||
           jsonb_build_array(jsonb_build_object('reason','unconfirmed_delivery','input_id',$2::text))
         where conversation_id=$1",
    )
    .bind(paused_conv)
    .bind(uncertain_input.to_string())
    .execute(&app.pool)
    .await
    .unwrap();
    let after: Value = app
        .get_in(paused_conv, paused.block_id, paused_revision)
        .await
        .json();
    assert_eq!(after["suggestion"]["text"], SUGGESTION);
    assert!(after["insert"].is_null(), "active pause: {after}");
    let refused = app
        .insert_in(paused_conv, &app.client, "insert-paused-historic", body)
        .await;
    assert_eq!(refused.status.as_u16(), 409);
    assert_eq!(error_code(&refused), "invalid_state");
    assert!(app.draft_in(paused_conv).await.is_none());

    // Привязка, выданная при доказанной истории, устаревает, как только
    // доказательство исчезает: POST перепроверяет под замком очереди.
    let (stale_conv, stale, _, _) = qualified_historic_shape(&app).await;
    let stale_revision = app.block_revision(stale.block_id).await;
    let view: Value = app
        .get_in(stale_conv, stale.block_id, stale_revision)
        .await
        .json();
    let stale_body = insert_body(&stale, &view);
    sqlx::query("update executions set native_conversation_id='native-other' where id=$1")
        .bind(stale.execution_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let refused = app
        .insert_in(stale_conv, &app.client, "insert-stale-historic", stale_body)
        .await;
    assert_eq!(refused.status.as_u16(), 409);
    assert_eq!(error_code(&refused), "invalid_state");
    assert!(app.draft_in(stale_conv).await.is_none());
}
