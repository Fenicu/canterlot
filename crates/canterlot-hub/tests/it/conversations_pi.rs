#![forbid(unsafe_code)]

//! Создание разговора с харнессом `pi` на машине, чей воркер его отчитал.
//! Проверяет приём фазы A: хаб не знает списка провайдеров заранее и принимает
//! строку `pi`, если она есть в снимке машины.

use canterlot_hub::{
    http::{self, AppState},
    testkit::{self, TestClient},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use axum::http::Method;

async fn fixture(
    pool: PgPool,
) -> (
    TestClient,
    Uuid,
    Uuid,
    Vec<canterlot_hub::session::TestLease>,
) {
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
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
    testkit::seed_catalog(&pool, machine).await;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,images,settings_midsession,\
         permission_modes,models) values($1,'pi','pi','Pi',true,true,$2,$3)",
    )
    .bind(machine)
    .bind(json!(["owner", "bypass"]))
    .bind(json!([{
        "id": "mock/m",
        "title": "Mock",
        "efforts": ["low", "off"],
        "images": true,
        "context_window": 32000,
    }]))
    .execute(&pool)
    .await
    .unwrap();
    let registry = deps.registry.clone();
    let caps = ["pilot_v1".to_owned(), "instructions_v1".to_owned()].to_vec();
    let lease = registry.connect_for_tests(machine, &caps);
    let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
    (client, machine, owner, vec![lease])
}

#[tokio::test]
async fn create_conversation_with_pi_harness_succeeds() {
    let pool = canterlot_hub::testkit::db().await;
    let (client, machine, _owner, _leases) = fixture(pool).await;
    let body = json!({
        "machine_id": machine,
        "harness": "pi",
        "workdir": "/tmp/w",
        "model": "mock/m",
        "effort": "low",
        "permission_mode": "owner",
    });
    let response = client
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some(&Uuid::now_v7().to_string()),
            Some(body),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let created: Value = response.json();
    let id = created["conversation_id"]
        .as_str()
        .expect("conversation id");
    let view = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{id}"),
            None,
            None,
        )
        .await;
    assert_eq!(view.status.as_u16(), 200);
    let view: Value = view.json();
    assert_eq!(view["harness"]["id"], "pi");
    assert_eq!(view["model"], "mock/m");
}
