//! Владельческая проекция обслуживания: только свои машины и свои задачи, пустая
//! очередь, захваченный и текущий состав, неизвестная передача, дрейф состава и снятие.

use std::collections::BTreeSet;

use axum::http::Method;
use canterlot_hub::{
    http::{self, AppState},
    machines::{self, RunnerSpec},
    maintenance::{self, MaintenanceOwner},
    owner_auth::{self, Secret},
    testkit::{self, TEST_ORIGIN, TestClient},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const FOREIGN_SESSION_TOKEN: &str = "foreign-session-token-0123456789abcdefghijk";

struct App {
    pool: PgPool,
    state: AppState,
    router: axum::Router,
    client: TestClient,
    owner: Uuid,
    installation_id: Uuid,
    _dir: tempfile::TempDir,
}

async fn app() -> App {
    let pool = testkit::db().await;
    let (deps, dir) = testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let installation_id = deps.installation.installation_id;
    let state = AppState::new(deps);
    let router = http::router(state.clone());
    let client = TestClient::in_process(router.clone()).as_owner();
    App {
        pool,
        state,
        router,
        client,
        owner,
        installation_id,
        _dir: dir,
    }
}

async fn foreign_owner(app: &App) -> Uuid {
    let owner = Uuid::now_v7();
    sqlx::query("insert into owners (id) values ($1)")
        .bind(owner)
        .execute(&app.pool)
        .await
        .unwrap();
    owner
}

async fn worker(app: &App, owner: Uuid, name: &str) -> Uuid {
    let machine = machines::add(&app.pool, owner, name).await.unwrap();
    sqlx::query("update machines set role='worker' where id=$1")
        .bind(machine.machine_id)
        .execute(&app.pool)
        .await
        .unwrap();
    machine.machine_id
}

async fn runner(app: &App, owner: Uuid, parent: Uuid, name: &str) -> Uuid {
    let machine = machines::add_runner(
        &app.pool,
        owner,
        name,
        &RunnerSpec {
            parent,
            root_dir: format!("/srv/{name}"),
            rank: 1,
            labels: vec!["build".into()],
        },
    )
    .await
    .unwrap();
    machine.machine_id
}

fn fence(installation_id: Uuid, carrier: Uuid, round: i64) -> MaintenanceOwner {
    MaintenanceOwner {
        installation_id,
        operation_id: Uuid::from_u128(0x7100 + round as u128),
        round,
        coordinator_id: Uuid::from_u128(0x7200),
        coordinator_generation: Uuid::from_u128(0x7201),
        carrier_id: carrier,
    }
}

async fn insert_job(
    app: &App,
    owner: Uuid,
    conversation: Option<Uuid>,
    machine: Option<Uuid>,
    carrier: Uuid,
    state: &str,
    requested: Option<Uuid>,
) -> Uuid {
    let id = Uuid::now_v7();
    let workdir = machine.map(|_| "/tmp/w");
    sqlx::query(
        "insert into jobs
           (id, owner_id, conversation_id, domain, machine_id, workdir, shell,
            timeout_seconds, state, carrier_id, requested_machine_id)
         values ($1, $2, $3, 'personal', $4, $5, 'true', 60, $6, $7, $8)",
    )
    .bind(id)
    .bind(owner)
    .bind(conversation)
    .bind(machine)
    .bind(workdir)
    .bind(state)
    .bind(carrier)
    .bind(requested)
    .execute(&app.pool)
    .await
    .unwrap();
    id
}

async fn seed_session(pool: &PgPool, owner: Uuid, token: &str) {
    assert!(owner_auth::token_shape_ok(token));
    sqlx::query(
        "insert into owner_sessions
           (id, owner_id, token_sha256, method, authenticated_at)
         values ($1, $2, $3, 'password', now())",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(owner_auth::digest(Secret::Session, token))
    .execute(pool)
    .await
    .unwrap();
}

/// В README установка single-owner: `gate_session` берёт владельца из
/// `state.installation.owner_id`. Для синтетической проверки второго владельца
/// собираем отдельный AppState-контекст с тем же пулом и подменённым владельцем
/// установки; это не multi-user сценарий production-аутентификации.
async fn other_owner_client(app: &App, owner: Uuid, token: &str) -> TestClient {
    seed_session(&app.pool, owner, token).await;
    let mut state = app.state.clone();
    state.installation.owner_id = owner;
    TestClient::in_process(http::router(state))
        .with_session(token)
        .with_header("Origin", TEST_ORIGIN)
        .with_header("X-Canterlot-Client", "1")
}

async fn status(app: &App) -> Value {
    let response = app
        .client
        .send(Method::GET, "/api/v1/maintenance", None, None)
        .await;
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    response.json::<Value>()
}

fn top_level_keys(body: &Value) -> BTreeSet<&str> {
    body.as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

fn machine_names(body: &Value) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = body["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|machine| {
            (
                machine["name"].as_str().unwrap().to_owned(),
                machine["role"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    rows.sort();
    rows
}

#[tokio::test]
async fn owner_sees_active_scope_and_empty_queue_without_private_details() {
    let app = app().await;
    let carrier = worker(&app, app.owner, "machine-a").await;
    let runner = runner(&app, app.owner, carrier, "runner-a").await;
    let unrelated = worker(&app, app.owner, "machine-b").await;
    let other_owner = foreign_owner(&app).await;
    let foreign = worker(&app, other_owner, "foreign-machine").await;
    let owner = fence(app.installation_id, carrier, 1);
    maintenance::begin(&app.pool, &owner, "secret raw reason")
        .await
        .unwrap();

    let body = status(&app).await;
    assert_eq!(
        top_level_keys(&body),
        BTreeSet::from([
            "active",
            "handoff_unknown",
            "scope_changed",
            "machines",
            "queued_jobs"
        ])
    );
    assert_eq!(body["active"], true);
    assert_eq!(body["handoff_unknown"], false);
    assert_eq!(body["scope_changed"], false);
    assert_eq!(body["queued_jobs"], json!([]));
    assert_eq!(
        machine_names(&body),
        vec![
            ("machine-a".to_owned(), "carrier".to_owned()),
            ("runner-a".to_owned(), "runner".to_owned()),
        ]
    );
    for machine in body["machines"].as_array().unwrap() {
        let keys: BTreeSet<&str> = machine
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, BTreeSet::from(["id", "name", "role"]));
    }
    let raw = body.to_string();
    assert!(!raw.contains("secret raw reason"));
    assert!(!raw.contains(&owner.operation_id.to_string()));
    assert!(!raw.contains(&owner.coordinator_id.to_string()));
    assert!(!raw.contains("foreign-machine"));
    assert!(!raw.contains("machine-b"));

    let conversation = testkit::seed_conversation(&app.pool, app.owner, carrier).await;
    let waiting = insert_job(
        &app,
        app.owner,
        Some(conversation),
        None,
        carrier,
        "waiting_runner",
        None,
    )
    .await;
    let queued = insert_job(
        &app,
        app.owner,
        None,
        Some(runner),
        carrier,
        "queued",
        Some(runner),
    )
    .await;
    let dispatched = insert_job(
        &app,
        app.owner,
        None,
        Some(carrier),
        carrier,
        "dispatched",
        None,
    )
    .await;
    let simple = insert_job(
        &app,
        app.owner,
        None,
        None,
        unrelated,
        "waiting_runner",
        None,
    )
    .await;
    let foreign_job = insert_job(
        &app,
        other_owner,
        None,
        Some(foreign),
        foreign,
        "queued",
        None,
    )
    .await;

    let body = status(&app).await;
    let queued_jobs = body["queued_jobs"].as_array().unwrap();
    let ids: BTreeSet<Uuid> = queued_jobs
        .iter()
        .map(|job| serde_json::from_value(job["id"].clone()).unwrap())
        .collect();
    assert_eq!(ids, BTreeSet::from([waiting, queued]));
    let waiting_row = queued_jobs
        .iter()
        .find(|job| job["id"].as_str() == Some(waiting.to_string().as_str()))
        .unwrap();
    assert_eq!(
        waiting_row["conversation_id"].as_str(),
        Some(conversation.to_string().as_str())
    );
    for job in queued_jobs {
        let keys: BTreeSet<&str> = job
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, BTreeSet::from(["id", "conversation_id"]));
    }
    let raw = body.to_string();
    assert!(!raw.contains(&dispatched.to_string()));
    assert!(!raw.contains(&simple.to_string()));
    assert!(!raw.contains(&foreign_job.to_string()));

    let anonymous = TestClient::in_process(app.router.clone());
    let refused = anonymous
        .send(Method::GET, "/api/v1/maintenance", None, None)
        .await;
    assert_eq!(refused.status, 401);

    let malformed = TestClient::in_process(app.router.clone())
        .with_session("foreign-session-token-0123456789abcdef")
        .with_header("Origin", TEST_ORIGIN)
        .with_header("X-Canterlot-Client", "1");
    let malformed_refused = malformed
        .send(Method::GET, "/api/v1/maintenance", None, None)
        .await;
    assert_eq!(malformed_refused.status, 401);

    let foreign_client = other_owner_client(&app, other_owner, FOREIGN_SESSION_TOKEN).await;
    let foreign_response = foreign_client
        .send(Method::GET, "/api/v1/maintenance", None, None)
        .await;
    assert_eq!(
        foreign_response.status,
        200,
        "{}",
        String::from_utf8_lossy(&foreign_response.body)
    );
    let foreign_body: Value = foreign_response.json();
    assert_eq!(foreign_body["active"], false);
    assert_eq!(foreign_body["machines"], json!([]));
    assert_eq!(foreign_body["queued_jobs"], json!([]));
    let foreign_raw = foreign_body.to_string();
    assert!(!foreign_raw.contains("machine-a"));
    assert!(!foreign_raw.contains("runner-a"));
    assert!(!foreign_raw.contains(&waiting.to_string()));
    let direct = maintenance::owner_status(&app.pool, other_owner)
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(&direct).unwrap(), foreign_body);
}

#[tokio::test]
async fn unknown_handoff_reports_scope_drift_without_raw_reason_and_union_members() {
    let app = app().await;
    let carrier = worker(&app, app.owner, "machine-a").await;
    let old_runner = runner(&app, app.owner, carrier, "runner-old").await;
    let owner = fence(app.installation_id, carrier, 1);
    maintenance::begin(&app.pool, &owner, "upgrade")
        .await
        .unwrap();
    maintenance::mark_handoff_unknown(&app.pool, &owner)
        .await
        .unwrap();
    // После неизвестной передачи состав меняется: новый раннер попадает в текущий охват,
    // прежний остаётся в захваченном.
    let new_runner = runner(&app, app.owner, carrier, "runner-new").await;

    let body = status(&app).await;
    assert_eq!(body["active"], true);
    assert_eq!(body["handoff_unknown"], true);
    assert_eq!(body["scope_changed"], true);
    assert_eq!(
        machine_names(&body),
        vec![
            ("machine-a".to_owned(), "carrier".to_owned()),
            ("runner-new".to_owned(), "runner".to_owned()),
            ("runner-old".to_owned(), "runner".to_owned()),
        ]
    );
    let ids: BTreeSet<Uuid> = body["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|machine| serde_json::from_value(machine["id"].clone()).unwrap())
        .collect();
    assert_eq!(ids, BTreeSet::from([carrier, old_runner, new_runner]));
    let raw = body.to_string();
    assert!(!raw.contains("membership_changed"));
    assert!(!raw.contains("generation_changed"));
    assert!(!raw.contains("upgrade"));
}

#[tokio::test]
async fn abort_clears_projection_and_foreign_hold_is_invisible_to_installation_owner() {
    let app = app().await;
    let carrier = worker(&app, app.owner, "machine-a").await;
    let owner = fence(app.installation_id, carrier, 1);
    maintenance::begin(&app.pool, &owner, "upgrade")
        .await
        .unwrap();
    assert_eq!(status(&app).await["active"], true);
    maintenance::abort_pre_handoff(&app.pool, &owner, "cancel")
        .await
        .unwrap();
    let cleared = status(&app).await;
    assert_eq!(cleared["active"], false);
    assert_eq!(cleared["handoff_unknown"], false);
    assert_eq!(cleared["scope_changed"], false);
    assert_eq!(cleared["machines"], json!([]));
    assert_eq!(cleared["queued_jobs"], json!([]));

    let other_owner = foreign_owner(&app).await;
    let foreign = worker(&app, other_owner, "foreign-machine").await;
    let foreign_owner_fence = fence(app.installation_id, foreign, 2);
    maintenance::begin(&app.pool, &foreign_owner_fence, "foreign upgrade")
        .await
        .unwrap();
    let hidden = status(&app).await;
    assert_eq!(hidden["active"], false);
    assert_eq!(hidden["machines"], json!([]));
    assert_eq!(hidden["queued_jobs"], json!([]));
    assert!(!hidden.to_string().contains("foreign-machine"));

    let foreign_client = other_owner_client(&app, other_owner, FOREIGN_SESSION_TOKEN).await;
    let visible_response = foreign_client
        .send(Method::GET, "/api/v1/maintenance", None, None)
        .await;
    assert_eq!(
        visible_response.status,
        200,
        "{}",
        String::from_utf8_lossy(&visible_response.body)
    );
    let visible: Value = visible_response.json();
    assert_eq!(visible["active"], true);
    assert_eq!(
        machine_names(&visible),
        vec![("foreign-machine".to_owned(), "carrier".to_owned())]
    );
    let direct = maintenance::owner_status(&app.pool, other_owner)
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(&direct).unwrap(), visible);
}
