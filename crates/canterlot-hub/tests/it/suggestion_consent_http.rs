//! Согласие владельца на подсказки следующего сообщения для Pi, Codex и OpenCode через HTTP:
//! строгий путь по харнессу, закрытая форма, ожидаемая ревизия и повтор с ключом.
//!
//! Согласие здесь — только запись настройки. Оно не разрешает запрос к модели и не трогает
//! старую настройку Claude Code.

use std::sync::Arc;

use axum::http::Method;
use canterlot_hub::{
    http::{self, AppState},
    prompt_suggestions,
    testkit::{self, TestClient, TestResponse},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Barrier;
use uuid::Uuid;

/// Единственная версия предупреждения о цене и полном контексте.
const NOTICE: i32 = 2;

struct App {
    owner: Uuid,
    pool: PgPool,
    router: axum::Router,
    client: TestClient,
    _dir: tempfile::TempDir,
}

impl App {
    async fn new(pool: &PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let router = http::router(AppState::new(deps));
        let client = TestClient::in_process(router.clone()).as_owner();
        Self {
            owner,
            pool: pool.clone(),
            router,
            client,
            _dir: dir,
        }
    }

    /// Второе устройство того же владельца: свой клиент, тот же хаб.
    fn device(&self) -> TestClient {
        TestClient::in_process(self.router.clone()).as_owner()
    }

    async fn get(&self, harness: &str) -> TestResponse {
        self.client
            .send(Method::GET, &path(harness), None, None)
            .await
    }

    async fn rows(&self) -> i64 {
        sqlx::query_scalar("select count(*) from suggestion_consent where owner_id = $1")
            .bind(self.owner)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn key_rows(&self, key: &str) -> i64 {
        sqlx::query_scalar("select count(*) from idempotency_keys where owner_id = $1 and key = $2")
            .bind(self.owner)
            .bind(key)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn path(harness: &str) -> String {
    format!("/api/v1/suggestion-consent/{harness}")
}

/// Ответ согласия целиком: ровно эти поля и ничего больше.
fn consent(harness: &str, enabled: bool, revision: i64, notice: Option<i32>) -> Value {
    json!({
        "harness": harness,
        "enabled": enabled,
        "revision": revision,
        "notice_version": notice,
        "required_notice_version": NOTICE,
    })
}

fn enable(expected_revision: i64) -> Value {
    json!({
        "enabled": true,
        "expected_revision": expected_revision,
        "notice_version": NOTICE,
    })
}

fn disable(expected_revision: i64) -> Value {
    json!({"enabled": false, "expected_revision": expected_revision})
}

async fn put(client: &TestClient, harness: &str, key: &str, body: Value) -> TestResponse {
    client
        .send(Method::PUT, &path(harness), Some(key), Some(body))
        .await
}

/// Тело как есть: форма запроса проверяется до разбора полей.
async fn put_raw(client: &TestClient, harness: &str, key: &str, body: &str) -> TestResponse {
    client
        .send_raw(
            Method::PUT,
            &path(harness),
            Some(key),
            body.as_bytes().to_vec(),
        )
        .await
}

fn code(response: &TestResponse) -> String {
    response.json::<Value>()["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("error code in {:?}", response.body))
        .to_owned()
}

async fn revision(pool: &PgPool, owner: Uuid, harness: &str) -> Option<(bool, i64, Option<i32>)> {
    sqlx::query_as(
        "select enabled, revision, notice_version from suggestion_consent
          where owner_id = $1 and harness = $2",
    )
    .bind(owner)
    .bind(harness)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn only_objects_are_accepted_and_rejected_input_keeps_the_key_free() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    // Позиционный массив разбирается в структуру теми же полями, будто это объект.
    for (harness, key, body) in [
        ("pi", "array-enabled", "[true, 0, 1]"),
        ("codex", "array-disabled", "[false, 0, null]"),
    ] {
        let write = put_raw(&app.client, harness, key, body).await;
        assert_eq!(write.status, 400, "{body}: {:?}", write.body);
        assert_eq!(code(&write), "invalid_request");
        assert_eq!(
            revision(&pool, app.owner, harness).await,
            None,
            "{body} не должен создавать строку"
        );
        assert_eq!(
            app.key_rows(key).await,
            0,
            "{body} не должен занимать ключ до проверки формы"
        );
        // Тот же ключ с правильным объектом проходит: отказ ключ не израсходовал.
        let accepted = put(&app.client, harness, key, enable(0)).await;
        assert_eq!(accepted.status, 200, "{body}: {:?}", accepted.body);
        assert_eq!(accepted.json::<Value>()["revision"], 1);
    }
    // Повтор поля в объекте по-прежнему отклоняется и тоже не занимает ключ.
    let duplicate = r#"{"enabled": false, "expected_revision": 0, "enabled": true}"#;
    let write = put_raw(&app.client, "opencode", "duplicate-field", duplicate).await;
    assert_eq!(write.status, 400, "{:?}", write.body);
    assert_eq!(code(&write), "invalid_request");
    assert_eq!(revision(&pool, app.owner, "opencode").await, None);
    assert_eq!(app.key_rows("duplicate-field").await, 0);
    let accepted = put(&app.client, "opencode", "duplicate-field", disable(0)).await;
    assert_eq!(accepted.status, 200, "{:?}", accepted.body);
    assert_eq!(
        accepted.json::<Value>(),
        consent("opencode", false, 1, None)
    );
}

#[tokio::test]
async fn owner_session_and_csrf_are_required() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    let anonymous = TestClient::in_process(app.router.clone());
    let with_csrf = anonymous
        .clone()
        .with_header("Origin", testkit::TEST_ORIGIN)
        .with_header("X-Canterlot-Client", "1");

    let read = anonymous.send(Method::GET, &path("pi"), None, None).await;
    assert_eq!(read.status, 401);
    assert_eq!(code(&read), "unauthenticated");
    let write = put(&with_csrf, "pi", "anonymous", enable(0)).await;
    assert_eq!(write.status, 401);
    assert_eq!(code(&write), "unauthenticated");

    // GET безопасен: сеанс без Origin читает.
    let session_only =
        TestClient::in_process(app.router.clone()).with_session(testkit::TEST_SESSION_TOKEN);
    let read = session_only
        .send(Method::GET, &path("pi"), None, None)
        .await;
    assert_eq!(read.status, 200);

    // PUT без Origin или без X-Canterlot-Client отклоняется до обработчика.
    let no_origin = TestClient::in_process(app.router.clone())
        .with_session(testkit::TEST_SESSION_TOKEN)
        .with_header("X-Canterlot-Client", "1");
    let write = put(&no_origin, "pi", "no-origin", enable(0)).await;
    assert_eq!(write.status, 403);
    assert_eq!(code(&write), "origin_rejected");
    let no_client = TestClient::in_process(app.router.clone())
        .with_session(testkit::TEST_SESSION_TOKEN)
        .with_header("Origin", testkit::TEST_ORIGIN);
    let write = put(&no_client, "pi", "no-client", enable(0)).await;
    assert_eq!(write.status, 403);
    assert_eq!(code(&write), "origin_rejected");
    assert_eq!(app.rows().await, 0, "отказы не создают строку");
}

#[tokio::test]
async fn absent_consent_reads_disabled_and_enabled_consent_reads_back() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    for harness in ["pi", "codex", "opencode"] {
        let read = app.get(harness).await;
        assert_eq!(read.status, 200);
        assert_eq!(read.headers["cache-control"], "no-store");
        assert_eq!(read.json::<Value>(), consent(harness, false, 0, None));
    }

    let write = put(&app.client, "pi", "enable", enable(0)).await;
    assert_eq!(write.status, 200, "{:?}", write.body);
    assert_eq!(write.headers["cache-control"], "no-store");
    assert_eq!(write.json::<Value>(), consent("pi", true, 1, Some(NOTICE)));
    // GET отдаёт записанное и ревизию не двигает.
    for _ in 0..2 {
        let read = app.get("pi").await;
        assert_eq!(read.json::<Value>(), consent("pi", true, 1, Some(NOTICE)));
    }
    // Соседние харнессы не затронуты.
    for harness in ["codex", "opencode"] {
        assert_eq!(
            app.get(harness).await.json::<Value>(),
            consent(harness, false, 0, None)
        );
    }
    assert_eq!(
        revision(&pool, app.owner, "pi").await,
        Some((true, 1, Some(NOTICE)))
    );
    let rows: i64 =
        sqlx::query_scalar("select count(*) from suggestion_consent where owner_id = $1")
            .bind(app.owner)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn harness_is_strict_and_excludes_claude_and_aliases() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    for (i, harness) in [
        "claude_code",
        "claude",
        "Claude",
        "PI",
        "pi-codex",
        "synthetic",
        "pi%20",
    ]
    .into_iter()
    .enumerate()
    {
        let read = app
            .client
            .send(Method::GET, &path(harness), None, None)
            .await;
        assert_eq!(read.status, 400, "GET {harness}: {:?}", read.body);
        assert_eq!(code(&read), "invalid_request");
        let write = put(&app.client, harness, &format!("bad-{i}"), enable(0)).await;
        assert_eq!(write.status, 400, "PUT {harness}: {:?}", write.body);
        assert_eq!(code(&write), "invalid_request");
    }
    assert_eq!(app.rows().await, 0);
}

#[tokio::test]
async fn closed_strict_body_rejects_coercion_extra_fields_and_missing_notice() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    let bodies = [
        json!({}),
        json!({"enabled": true}),
        json!({"expected_revision": 0}),
        json!({"enabled": true, "expected_revision": 0}),
        json!({"enabled": true, "expected_revision": 0, "notice_version": null}),
        json!({"enabled": true, "expected_revision": 0, "notice_version": 0}),
        json!({"enabled": true, "expected_revision": 0, "notice_version": NOTICE + 1}),
        // Старое тело версии 1: прежнее предупреждение больше не даёт согласия.
        json!({"enabled": true, "expected_revision": 0, "notice_version": 1}),
        json!({"enabled": "true", "expected_revision": 0, "notice_version": NOTICE}),
        json!({"enabled": 1, "expected_revision": 0, "notice_version": NOTICE}),
        json!({"enabled": true, "expected_revision": "0", "notice_version": NOTICE}),
        json!({"enabled": true, "expected_revision": 0.5, "notice_version": NOTICE}),
        json!({"enabled": true, "expected_revision": 0, "notice_version": "1"}),
        json!({"enabled": false, "expected_revision": -1}),
        json!({"enabled": false, "expected_revision": 9223372036854775808_u64}),
        json!({"enabled": false, "expected_revision": 0, "notice_version": null, "force": true}),
        json!({"enabled": false, "expected_revision": 0, "owner_id": app.owner}),
        json!({"enabled": false, "expected_revision": 0, "harness": "codex"}),
        json!({"enabled": false, "expected_revision": 0, "proposal": {"harness": "codex"}}),
    ];
    for (i, body) in bodies.into_iter().enumerate() {
        let write = put(&app.client, "pi", &format!("strict-{i}"), body.clone()).await;
        assert_eq!(write.status, 400, "{body}: {:?}", write.body);
        assert_eq!(code(&write), "invalid_request", "{body}");
    }
    assert_eq!(app.rows().await, 0);

    // Выключение без подтверждения предупреждения допустимо и создаёт строку.
    let write = put(&app.client, "pi", "disable-first", disable(0)).await;
    assert_eq!(write.status, 200, "{:?}", write.body);
    assert_eq!(write.json::<Value>(), consent("pi", false, 1, None));
    // А включение по-прежнему требует действующей версии предупреждения.
    let write = put(
        &app.client,
        "pi",
        "enable-without-notice",
        json!({"enabled": true, "expected_revision": 1}),
    )
    .await;
    assert_eq!(write.status, 400);
    assert_eq!(code(&write), "invalid_request");
    assert_eq!(
        revision(&pool, app.owner, "pi").await,
        Some((false, 1, None))
    );
}

#[tokio::test]
async fn idempotent_replay_returns_the_first_answer_and_other_requests_conflict() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    let first = put(&app.client, "pi", "same-key", enable(0)).await;
    assert_eq!(first.status, 200, "{:?}", first.body);
    assert_eq!(first.json::<Value>(), consent("pi", true, 1, Some(NOTICE)));

    let replay = put(&app.client, "pi", "same-key", enable(0)).await;
    assert_eq!(replay.status, first.status);
    assert_eq!(replay.body, first.body, "повтор байт в байт");
    assert_eq!(
        revision(&pool, app.owner, "pi").await,
        Some((true, 1, Some(NOTICE))),
        "повтор не увеличивает ревизию"
    );

    // Тот же ключ на другом харнессе — конфликт, а не ответ про pi.
    let cross = put(&app.client, "codex", "same-key", enable(0)).await;
    assert_eq!(cross.status, 409, "{:?}", cross.body);
    assert_eq!(code(&cross), "idempotency_conflict");
    assert_eq!(revision(&pool, app.owner, "codex").await, None);

    // Тот же ключ с другим телом — конфликт, состояние pi не меняется.
    let changed = put(&app.client, "pi", "same-key", disable(1)).await;
    assert_eq!(changed.status, 409);
    assert_eq!(code(&changed), "idempotency_conflict");
    assert_eq!(
        revision(&pool, app.owner, "pi").await,
        Some((true, 1, Some(NOTICE)))
    );

    // Тот же ключ на старой настройке Claude — тоже конфликт.
    let legacy = app
        .client
        .send(
            Method::PUT,
            "/api/v1/prompt-suggestion-settings",
            Some("same-key"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(legacy.status, 409);
    assert_eq!(code(&legacy), "idempotency_conflict");
    let keys: i64 = sqlx::query_scalar(
        "select count(*) from idempotency_keys where owner_id = $1 and key = 'same-key'",
    )
    .bind(app.owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(keys, 1);
}

#[tokio::test]
async fn racing_puts_with_one_key_apply_exactly_one_change() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let client = app.device();
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            put(&client, "pi", "racing-key", enable(0)).await
        }));
    }
    let mut bodies = Vec::new();
    for task in tasks {
        let response = task.await.unwrap();
        assert_eq!(response.status, 200, "{:?}", response.body);
        bodies.push(response.json::<Value>());
    }
    assert_eq!(
        bodies[0],
        consent("pi", true, 1, Some(NOTICE)),
        "оба устройства видят первый ответ"
    );
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(
        revision(&pool, app.owner, "pi").await,
        Some((true, 1, Some(NOTICE)))
    );
    let keys: i64 = sqlx::query_scalar(
        "select count(*) from idempotency_keys where owner_id = $1 and key = 'racing-key'",
    )
    .bind(app.owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(keys, 1);
}

#[tokio::test]
async fn two_devices_with_the_same_expected_revision_have_one_conflict() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    let write = put(&app.client, "opencode", "seed", enable(0)).await;
    assert_eq!(write.status, 200);

    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = Vec::new();
    for body in [disable(1), enable(1)] {
        let client = app.device();
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            put(&client, "opencode", &Uuid::now_v7().to_string(), body).await
        }));
    }
    let mut statuses = Vec::new();
    for task in tasks {
        let response = task.await.unwrap();
        statuses.push((response.status.as_u16(), response));
    }
    statuses.sort_by_key(|(status, _)| *status);
    assert_eq!(statuses[0].0, 200, "{:?}", statuses[0].1.body);
    assert_eq!(statuses[1].0, 409, "{:?}", statuses[1].1.body);
    assert_eq!(code(&statuses[1].1), "version_conflict");
    let stored = revision(&pool, app.owner, "opencode").await.unwrap();
    assert_eq!(stored.1, 2, "ровно одна запись после гонки");
    assert_eq!(
        stored.0,
        statuses[0].1.json::<Value>()["enabled"].as_bool().unwrap()
    );
    assert_eq!(
        app.get("opencode").await.json::<Value>()["revision"],
        stored.1
    );
}

#[tokio::test]
async fn off_then_on_invalidates_the_old_revision() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    assert_eq!(put(&app.client, "codex", "on", enable(0)).await.status, 200);
    let off = put(&app.client, "codex", "off", disable(1)).await;
    assert_eq!(off.status, 200);
    assert_eq!(
        off.json::<Value>(),
        consent("codex", false, 2, Some(NOTICE)),
        "выключение сохраняет подтверждённую версию"
    );

    // Старая ревизия после выключения не возвращает согласие.
    let stale = put(&app.client, "codex", "stale", enable(1)).await;
    assert_eq!(stale.status, 409);
    assert_eq!(code(&stale), "version_conflict");
    assert_eq!(
        revision(&pool, app.owner, "codex").await,
        Some((false, 2, Some(NOTICE)))
    );

    let on = put(&app.client, "codex", "again", enable(2)).await;
    assert_eq!(on.status, 200);
    assert_eq!(on.json::<Value>(), consent("codex", true, 3, Some(NOTICE)));
    assert_eq!(
        app.get("codex").await.json::<Value>()["revision"],
        3,
        "ревизия не сбрасывается после выкл → вкл"
    );
}

#[tokio::test]
async fn revision_overflow_is_a_conflict_and_does_not_leak_the_value() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    sqlx::query(
        "insert into suggestion_consent
             (owner_id, harness, enabled, revision, notice_version)
         values ($1, 'pi', true, $2, $3)",
    )
    .bind(app.owner)
    .bind(i64::MAX)
    .bind(NOTICE)
    .execute(&pool)
    .await
    .unwrap();
    let write = put(&app.client, "pi", "overflow", disable(i64::MAX)).await;
    assert_eq!(write.status, 409, "{:?}", write.body);
    assert_eq!(code(&write), "version_conflict");
    assert!(
        !String::from_utf8_lossy(&write.body).contains(&i64::MAX.to_string()),
        "отказ не повторяет значение ревизии"
    );
    assert_eq!(
        revision(&pool, app.owner, "pi").await,
        Some((true, i64::MAX, Some(NOTICE)))
    );
}

#[tokio::test]
async fn consent_grants_no_model_call_and_leaves_the_legacy_setting_alone() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    assert_eq!(
        put(&app.client, "pi", "enable", enable(0)).await.status,
        200
    );

    let mut conn = pool.acquire().await.unwrap();
    assert!(
        prompt_suggestions::settings(&mut conn, app.owner)
            .await
            .unwrap()
            .enabled,
        "старая настройка Claude по умолчанию включена"
    );
    for (harness, expected) in [
        ("claude_code", true),
        ("pi", false),
        ("codex", false),
        ("opencode", false),
    ] {
        assert_eq!(
            prompt_suggestions::enabled_for_start(&mut conn, app.owner, harness, false)
                .await
                .unwrap(),
            expected,
            "согласие не разрешает запрос к модели для {harness}"
        );
    }
    drop(conn);

    let legacy = app
        .client
        .send(
            Method::GET,
            "/api/v1/prompt-suggestion-settings",
            None,
            None,
        )
        .await;
    assert_eq!(legacy.status, 200);
    assert_eq!(legacy.json::<Value>(), json!({"enabled": true}));
    let legacy = app
        .client
        .send(
            Method::PUT,
            "/api/v1/prompt-suggestion-settings",
            Some("legacy-off"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(legacy.status, 200);
    assert_eq!(legacy.json::<Value>(), json!({"enabled": false}));
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        !prompt_suggestions::enabled_for_start(&mut conn, app.owner, "claude_code", false)
            .await
            .unwrap()
    );
    // Согласие Pi от этого не изменилось и по-прежнему ничего не разрешает.
    assert!(
        !prompt_suggestions::enabled_for_start(&mut conn, app.owner, "pi", false)
            .await
            .unwrap()
    );
    drop(conn);
    assert_eq!(
        app.get("pi").await.json::<Value>(),
        consent("pi", true, 1, Some(NOTICE))
    );
    let legacy = app
        .client
        .send(
            Method::PUT,
            "/api/v1/prompt-suggestion-settings",
            Some("legacy-on"),
            Some(json!({"enabled": true})),
        )
        .await;
    assert_eq!(legacy.status, 200);
    assert_eq!(legacy.json::<Value>(), json!({"enabled": true}));
    assert_eq!(
        app.get("pi").await.json::<Value>(),
        consent("pi", true, 1, Some(NOTICE)),
        "старая настройка Claude не трогает согласие"
    );
}

/// Миграция 0188: согласие версии 1 не переносится ни одной строке, включая уже
/// выключенные, а ревизия только растёт. Подтверждённая ревизия блока необязательна,
/// но ноль и отрицательное значение запрещены.
#[sqlx::test(migrations = false)]
async fn migration_0188_clears_version_one_consent_and_adds_block_revision(pool: PgPool) {
    let old = sqlx::migrate::Migrator {
        migrations: canterlot_hub::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 188)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let seed = testkit::seed(&pool).await;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions (id, conversation_id, generation, state)
         values ($1, $2, 1, 'running')",
    )
    .bind(execution)
    .bind(seed.conversation_id)
    .execute(&pool)
    .await
    .unwrap();
    testkit::seed_recorded_turn(&pool, seed.conversation_id).await;
    for (harness, enabled, revision, notice) in [
        ("pi", true, 5_i64, Some(1)),
        ("codex", false, 2, Some(1)),
        ("opencode", false, 1, None),
    ] {
        sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, $2, $3, $4, $5)",
        )
        .bind(seed.owner_id)
        .bind(harness)
        .bind(enabled)
        .bind(revision)
        .bind(notice)
        .execute(&pool)
        .await
        .unwrap();
    }

    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();

    let rows: Vec<(String, bool, i64, Option<i32>)> = sqlx::query_as(
        "select harness, enabled, revision, notice_version from suggestion_consent
          where owner_id = $1 order by harness",
    )
    .bind(seed.owner_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("codex".to_owned(), false, 3, None),
            ("opencode".to_owned(), false, 2, None),
            ("pi".to_owned(), false, 6, None),
        ],
        "every row, including a disabled one, loses version 1 consent"
    );

    // Включение снова требует именно версию 2; версия 1 не даёт разрешения.
    for (notice, ok) in [(Some(1), false), (None, false), (Some(2), true)] {
        let result = sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, 'pi', true, 10, $2)
             on conflict (owner_id, harness) do update
                 set enabled = true, revision = 11, notice_version = excluded.notice_version",
        )
        .bind(seed.owner_id)
        .bind(notice)
        .execute(&pool)
        .await;
        assert_eq!(result.is_ok(), ok, "notice {notice:?}");
        if ok {
            sqlx::query("delete from suggestion_consent where owner_id = $1")
                .bind(seed.owner_id)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    let direct: bool = sqlx::query_scalar(
        "select direct_owner_input from inputs where conversation_id = $1 limit 1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!direct, "old inputs are not marked as direct owner input");

    let block = Uuid::now_v7();
    sqlx::query(
        "insert into blocks (block_id, execution_id, conversation_id, kind, state, rev)
         values ($1, $2, $3, 'text', 'final', 1)",
    )
    .bind(block)
    .bind(execution)
    .bind(seed.conversation_id)
    .execute(&pool)
    .await
    .unwrap();
    let stored: Option<i64> =
        sqlx::query_scalar("select inline_suggestion_revision from blocks where block_id = $1")
            .bind(block)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, None, "old blocks are not backfilled");
    for value in [0_i64, -1] {
        assert!(
            sqlx::query("update blocks set inline_suggestion_revision = $2 where block_id = $1")
                .bind(block)
                .bind(value)
                .execute(&pool)
                .await
                .is_err(),
            "{value} must violate the check"
        );
    }
    sqlx::query("update blocks set inline_suggestion_revision = 2 where block_id = $1")
        .bind(block)
        .execute(&pool)
        .await
        .unwrap();
}
