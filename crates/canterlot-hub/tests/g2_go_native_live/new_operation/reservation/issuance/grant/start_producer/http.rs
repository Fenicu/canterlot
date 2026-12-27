use super::*;
use axum::http::Method;
use canterlot_hub::{
    http::router,
    testkit::{TestClient, TestResponse},
};
use serde_json::{Value, json};

use super::cancellation::{Boundary, KEY, cancel_request, receipts};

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

fn start_frame(frame: &pb::ControlDown) -> bool {
    matches!(
        frame.msg.as_ref(),
        Some(pb::control_down::Msg::Command(pb::Command {
            kind: Some(
                pb::command::Kind::GoNativeStart(_)
                    | pb::command::Kind::StartExecution(_)
                    | pb::command::Kind::GoStart(_)
            ),
            ..
        }))
    )
}

async fn cancel_create(pool: PgPool, harness: &str, boundary: Boundary) {
    let (mut g, approval) = ready(pool, harness).await;
    let f = &mut g.f;
    let owner = client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    let body = selected(f, &owner, harness).await;
    cancel_request(f, post(&owner, KEY, &body), boundary).await;
    if boundary == Boundary::BeforeReceiptRollback {
        assert!(receipts(f).await.is_empty());
        assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
        let end = marker(f, Uuid::now_v7());
        assert!(
            !drain_until_marker(&mut f.peer, end)
                .await
                .iter()
                .any(start_frame)
        );
        // Только теперь этот ключ может принять исходное создание.
        assert_eq!(post(&owner, KEY, &body).await.status.as_u16(), 201);
    }

    let [saved]: [Value; 1] = receipts(f)
        .await
        .try_into()
        .expect("one durable Start receipt");
    let created = &saved["receipt"];
    assert_eq!(created["started"], false);
    let id: Uuid = serde_json::from_value(created["conversation_id"].clone()).unwrap();
    let (execution, command, connection): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "select r.execution_id,r.command_id,t.connection_id from go_native_reservations r
         join go_native_transfer_intents t using(command_id) where r.conversation_id=$1 and r.start_anchor",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(connection, f.scope().control);
    let first = timeout(WAIT, async {
        loop {
            let frame = f.peer.down.message().await.unwrap().expect("live Control");
            if start_frame(&frame) {
                break frame;
            }
        }
    })
    .await;

    let replay = post(&owner, KEY, &body).await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(&replay.json::<Value>(), created);
    let mut changed = body;
    changed["workdir"] = json!("/tmp/other");
    let conflict = post(&owner, KEY, &changed).await;
    assert_eq!(conflict.status.as_u16(), 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let end = marker(f, execution);
    assert!(
        !drain_until_marker(&mut f.peer, end)
            .await
            .iter()
            .any(start_frame)
    );
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
    assert_eq!(receipts(f).await, vec![saved]);

    let first = first.expect("committed Start must reach the original Control before replay");
    let Some(pb::control_down::Msg::Command(frame)) = first.msg else {
        unreachable!()
    };
    assert_eq!(frame.command_id, command.to_string());
    assert_eq!(frame.execution_id, execution.to_string());
    let Some(pb::command::Kind::GoNativeStart(start)) = frame.kind else {
        panic!("ordinary Start fallback after cancellation");
    };
    let opts = start.start.unwrap();
    assert_eq!(opts.conversation_id, id.to_string());
    assert_eq!(
        (&*opts.harness, &*opts.permission_mode),
        (harness, "bypass")
    );
    assert_eq!(
        start.binding.unwrap().approval_request_id,
        approval.request_id.to_string()
    );
}

#[tokio::test]
async fn native_http_opencode_commit_survives_cancellation() {
    cancel_create(testkit::db().await, "opencode", Boundary::Commit).await;
}

#[tokio::test]
async fn native_http_pi_commit_survives_cancellation() {
    cancel_create(testkit::db().await, "pi", Boundary::Commit).await;
}

#[tokio::test]
async fn native_http_cancelled_before_receipt_allows_fresh_retry() {
    cancel_create(
        testkit::db().await,
        "opencode",
        Boundary::BeforeReceiptRollback,
    )
    .await;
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
