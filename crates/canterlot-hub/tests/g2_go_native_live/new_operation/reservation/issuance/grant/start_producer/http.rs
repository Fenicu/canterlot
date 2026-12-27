use super::*;
use axum::http::Method;
use canterlot_hub::{
    http::router,
    testkit::{TestClient, TestResponse},
};
use serde_json::{Value, json};

const CREATE: &str = "/api/v1/conversations/go-native";

fn client(f: &Fixture, release: ReleaseGates) -> TestClient {
    let mut state = f.hub.app().clone();
    state.release = release;
    TestClient::in_process(router(state))
}

async fn selected(f: &Fixture, owner: &TestClient, harness: &str) -> Value {
    let view = owner
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(view.status.as_u16(), 200);
    let view: Value = view.json();
    assert_eq!(view["native_start_available"], true);
    let choice = view["native_choices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["label"] == MAIN.1 && row["effort"] == "low")
        .expect("exact subscription and effort in owner inventory");
    assert_eq!(choice["status"], "measured");
    assert_eq!(choice["harness"], harness);
    json!({
        "machine_id": f.scope().machine, "label": choice["label"], "revision": choice["revision"],
        "harness": harness, "model": MODEL, "effort": "low",
        "workdir": "/tmp/synthetic", "permission_mode": "bypass"
    })
}

async fn post(client: &TestClient, key: &str, body: &Value) -> TestResponse {
    client
        .send(Method::POST, CREATE, Some(key), Some(body.clone()))
        .await
}

async fn creates_exactly_once(pool: PgPool, harness: &str) {
    let (mut g, receipt) = ready(pool, harness).await;
    let f = &mut g.f;
    let owner = client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    let body = selected(f, &owner, harness).await;
    let (first, duplicate) = tokio::join!(
        post(&owner, "native-once", &body),
        post(&owner, "native-once", &body)
    );
    assert_eq!(first.status.as_u16(), 201);
    assert_eq!(duplicate.status.as_u16(), 201);
    assert_eq!(first.body, duplicate.body);
    let created: Value = first.json();
    assert_eq!(created["started"], false);
    let id: Uuid = serde_json::from_value(created["conversation_id"].clone()).unwrap();
    let end = marker(f, id);
    let frames = starts(drain_until_marker(&mut f.peer, end).await);
    let [frame] = frames.as_slice() else {
        panic!("expected exactly one native Start on authenticated Control");
    };
    let Some(pb::command::Kind::GoNativeStart(start)) = &frame.kind else {
        unreachable!()
    };
    let opts = start.start.as_ref().unwrap();
    let binding = start.binding.as_ref().unwrap();
    assert_eq!(opts.conversation_id, id.to_string());
    assert_eq!(
        (
            &*opts.harness,
            &*opts.model,
            &*opts.effort,
            &*opts.workdir,
            &*opts.permission_mode
        ),
        (harness, MODEL, "low", "/tmp/synthetic", "bypass")
    );
    assert_eq!(opts.instructions.as_ref().unwrap().mode, "clean");
    assert_eq!(
        (&*binding.profile_name, &*binding.usage_source),
        (MAIN.0, MAIN.1)
    );
    assert_eq!(binding.approval_request_id, receipt.request_id.to_string());

    let mut replacement = start_report(harness);
    replacement.go_native_catalog.as_mut().unwrap().entries[0].native_revision =
        Uuid::now_v7().to_string();
    publish(&f.hub, &f.machine, &mut f.peer, replacement).await;
    let replay = post(&owner, "native-once", &body).await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(replay.body, first.body);
    let disabled = client(f, ReleaseGates::RELEASE).as_owner();
    let replay_without_release = post(&disabled, "native-once", &body).await;
    assert_eq!(replay_without_release.status.as_u16(), 201);
    assert_eq!(replay_without_release.json::<Value>(), created);
    let mut changed = body;
    changed["workdir"] = json!("/tmp/other");
    let conflict = post(&owner, "native-once", &changed).await;
    assert_eq!(conflict.status.as_u16(), 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let end = marker(f, id);
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
    let recorded: Vec<Value> = sqlx::query_scalar(
        "select response->'receipt' from idempotency_keys where owner_id=$1 and key='native-once'",
    )
    .bind(f.scope().owner)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(recorded, vec![created]);
}

#[tokio::test]
async fn native_http_opencode() {
    creates_exactly_once(testkit::db().await, "opencode").await;
}

#[tokio::test]
async fn native_http_pi() {
    creates_exactly_once(testkit::db().await, "pi").await;
}

#[tokio::test]
async fn native_http_refusals_leave_no_work() {
    let (mut g, _) = ready(testkit::db().await, "opencode").await;
    let f = &mut g.f;
    let enabled = client(f, ReleaseGates::tests_with_go_native_execution());
    let owner = enabled.clone().as_owner();
    let body = selected(f, &owner, "opencode").await;
    let disabled = client(f, ReleaseGates::RELEASE).as_owner();
    assert_eq!(post(&disabled, "guard", &body).await.status.as_u16(), 409);
    let anonymous = enabled.as_owner().without_header("Cookie");
    assert_eq!(post(&anonymous, "guard", &body).await.status.as_u16(), 401);
    let mut shutting_down = f.hub.app().clone();
    shutting_down.release = ReleaseGates::tests_with_go_native_execution();
    shutting_down.shutdown = tokio_util::sync::CancellationToken::new();
    shutting_down.shutdown.cancel();
    let maintenance = TestClient::in_process(router(shutting_down)).as_owner();
    assert_eq!(
        post(&maintenance, "guard", &body).await.status.as_u16(),
        503
    );
    let no_csrf = owner.clone().without_header("X-Canterlot-Client");
    assert_eq!(post(&no_csrf, "guard", &body).await.status.as_u16(), 403);
    for (field, value) in [
        ("initial_text", json!("synthetic")),
        ("profile", json!(MAIN.0)),
        ("permission_mode", json!("invalid")),
        ("workdir", json!("relative")),
    ] {
        let mut bad = body.clone();
        bad[field] = value;
        let result = post(&owner, "guard", &bad).await;
        assert!(
            matches!(result.status.as_u16(), 400 | 422),
            "{field}: {:?}",
            result.status
        );
    }
    let mut wrong_label = body.clone();
    wrong_label["label"] = json!(MAIN.0);
    assert_eq!(
        post(&owner, "guard", &wrong_label).await.status.as_u16(),
        409
    );
    f.approve(MAIN.0).await;
    reading_now(f).await;
    let current = selected(f, &owner, "opencode").await;
    assert_ne!(body["revision"], current["revision"]);
    assert_eq!(post(&owner, "guard", &body).await.status.as_u16(), 409);
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    let saved: i64 = sqlx::query_scalar(
        "select count(*) from idempotency_keys where owner_id=$1 and key='guard'",
    )
    .bind(f.scope().owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(saved, 0);
}
