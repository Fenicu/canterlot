use super::*;
use axum::http::Method;
use canterlot_hub::{
    http::router,
    testkit::{TestClient, TestResponse},
};
use serde_json::{Value, json};

use super::cancellation::{Boundary, KEY, cancel_request, receipts};

const CREATE: &str = "/api/v1/conversations/go-native";
pub(super) const FREE_MODEL: &str = "opencode-go/beam-free";

pub(super) fn client(f: &Fixture, release: ReleaseGates) -> TestClient {
    let mut state = f.hub.app().clone();
    state.release = release;
    TestClient::in_process(router(state))
}

pub(super) async fn inventory(owner: &TestClient) -> Vec<Value> {
    let view = owner
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(view.status.as_u16(), 200);
    let view: Value = view.json();
    assert_eq!(view["native_start_available"], true);
    view["native_choices"].as_array().unwrap().clone()
}

pub(super) fn model_choice<'a>(rows: &'a [Value], target: &str) -> &'a Value {
    rows.iter()
        .find(|row| row["label"] == MAIN.1 && row["model"] == target && row["effort"] == "low")
        .expect("exact subscription, model and effort in owner inventory")
}

pub(super) fn start_body(f: &Fixture, choice: &Value) -> Value {
    json!({
        "machine_id": f.scope().machine, "label": choice["label"], "revision": choice["revision"],
        "harness": choice["harness"], "model": choice["model"], "effort": choice["effort"],
        "workdir": "/tmp/synthetic", "permission_mode": "bypass"
    })
}

async fn selected(f: &Fixture, owner: &TestClient, harness: &str) -> Value {
    let rows = inventory(owner).await;
    let choice = model_choice(&rows, MODEL);
    assert_eq!(choice["status"], "measured");
    assert_eq!(choice["harness"], harness);
    start_body(f, choice)
}

async fn post(client: &TestClient, key: &str, body: &Value) -> TestResponse {
    client
        .send(Method::POST, CREATE, Some(key), Some(body.clone()))
        .await
}

fn free_report(harness: &str) -> pb::MachineReport {
    let mut report = start_report(harness);
    report.go_native_catalog.as_mut().unwrap().entries[0]
        .models
        .extend([
            model(FREE_MODEL, &["low"], "low"),
            model(MODEL_SECOND, &["low"], "low"),
        ]);
    report
}

pub(super) async fn free_fixture(pool: PgPool, harness: &str) -> GrantFixture {
    let mut g = GrantFixture::new(pool, &[CAPABILITY_INSTRUCTIONS_V1], None, |_| {}).await;
    let report = free_report(harness);
    publish(&g.f.hub, &g.f.machine, &mut g.f.peer, report).await;
    g
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_664_identical_report_at_dequeue_fences_original_http_start() {
    use canterlot_hub::{fault_injection::Point, grpc::Ingest as _};

    let pool = testkit::db().await;
    let mut g = free_fixture(pool, "pi").await;
    let f = &mut g.f;
    activate(f).await;
    f.approve(MAIN.0).await;
    let owner = client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    let rows = inventory(&owner).await;
    let body = start_body(f, model_choice(&rows, FREE_MODEL));
    let registry = &f.hub.registry;
    let Scope {
        owner: id,
        machine,
        control: connection,
        restore,
    } = f.scope();
    let current = || {
        registry
            .test_readiness_scope(id, machine, connection, restore)
            .unwrap()
    };
    let (before, catalog) = current();
    let paused = f.hub.faults.pause_next(Point::BeforeNativeStartSend);
    let first = post(&owner, KEY, &body).await;
    assert_eq!(first.status.as_u16(), 201);
    let release = timeout(WAIT, paused).await.unwrap().unwrap();
    assert_eq!(current().0, before);

    // Читатель Control уже снял билет. Ранее принятый отчёт завершает
    // обработку в отдельной очереди CJ на том же соединении.
    let link = registry.report_link(machine, connection).unwrap();
    let ingest = Ingest::new(f.pool.clone()).with_registry(registry.clone());
    ingest
        .machine_report_commit(machine, link, free_report("pi"))
        .await
        .unwrap();
    ingest.machine_report_snapshot(machine, link).await.unwrap();
    let (after, same) = current();
    assert_eq!(same, catalog);
    assert_eq!(after.report_generation, before.report_generation + 1);
    assert_eq!(after.incarnation, before.incarnation);
    release.send(()).unwrap();
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    let replay = post(&owner, KEY, &body).await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(replay.body, first.body);
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
}

async fn creates_exactly_once(pool: PgPool, harness: &str, pricing: pb::GoPricing) {
    let (mut g, receipt) = if pricing == pb::GoPricing::Free {
        let g = free_fixture(pool, harness).await;
        activate(&g.f).await;
        let receipt = g.f.approve(MAIN.0).await;
        assert!(matches!(
            g.f.eligible(MAIN.0).await,
            Eligibility::AwaitingFreshPoll(_)
        ));
        (g, receipt)
    } else {
        ready(pool, harness).await
    };
    let f = &mut g.f;
    let owner = client(f, ReleaseGates::RELEASE).as_owner();
    let target = if pricing == pb::GoPricing::Free {
        FREE_MODEL
    } else {
        MODEL
    };
    let body = if pricing == pb::GoPricing::Free {
        let rows = inventory(&owner).await;
        for model in [MODEL, MODEL_SECOND] {
            let paid = model_choice(&rows, model);
            assert_eq!(paid["status"], "awaiting_measurement");
            assert!(paid.get("revision").is_none());
        }
        let free = model_choice(&rows, target);
        assert_eq!(free["status"], "known_free");
        assert!(free["revision"].is_string());
        let body = start_body(f, free);
        let disabled = client(f, ReleaseGates::tests_without_go_native_execution()).as_owner();
        assert_eq!(
            post(&disabled, "free-guard", &body).await.status.as_u16(),
            409
        );

        let mut wrong_model = body.clone();
        wrong_model["model"] = json!(MODEL_SECOND);
        assert_eq!(
            post(&owner, "free-guard", &wrong_model)
                .await
                .status
                .as_u16(),
            409
        );
        assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
        body
    } else {
        selected(f, &owner, harness).await
    };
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
    let frames = drain_until_marker(&mut f.peer, end).await;
    assert_eq!(frames.iter().filter(|frame| start_frame(frame)).count(), 1);
    let frames = starts(frames);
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
        (harness, target, "low", "/tmp/synthetic", "bypass")
    );
    assert_eq!(opts.instructions.as_ref().unwrap().mode, "clean");
    assert_eq!(
        (&*binding.profile_name, &*binding.usage_source),
        (MAIN.0, MAIN.1)
    );
    assert_eq!(binding.approval_request_id, receipt.request_id.to_string());
    assert_eq!(binding.pricing, pricing as i32);

    let mut replacement = start_report(harness);
    replacement.go_native_catalog.as_mut().unwrap().entries[0].native_revision =
        Uuid::now_v7().to_string();
    publish(&f.hub, &f.machine, &mut f.peer, replacement).await;
    let replay = post(&owner, "native-once", &body).await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(replay.body, first.body);
    let disabled = client(f, ReleaseGates::tests_without_go_native_execution()).as_owner();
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
    creates_exactly_once(testkit::db().await, "opencode", pb::GoPricing::Paid).await;
}

#[tokio::test]
async fn native_http_pi() {
    creates_exactly_once(testkit::db().await, "pi", pb::GoPricing::Paid).await;
}

#[tokio::test]
async fn native_http_free_opencode_without_named_sample() {
    creates_exactly_once(testkit::db().await, "opencode", pb::GoPricing::Free).await;
}

#[tokio::test]
async fn native_http_free_pi_without_named_sample() {
    creates_exactly_once(testkit::db().await, "pi", pb::GoPricing::Free).await;
}

#[tokio::test]
async fn native_http_free_choice_is_stale_after_repricing_with_healthy_paid_sample() {
    let (mut g, _) = ready(testkit::db().await, "opencode").await;
    let f = &mut g.f;
    let mut free = f.hub.app().clone();
    free.release = ReleaseGates::tests_with_go_native_execution();
    free.registry = free_price_registry(f);
    let free = TestClient::in_process(router(free)).as_owner();
    let rows = inventory(&free).await;
    let original = start_body(f, model_choice(&rows, MODEL));

    let paid = client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    let current = selected(f, &paid, "opencode").await;
    let end = marker(f, Uuid::now_v7());
    let response = post(&paid, "repriced", &original).await;
    assert_eq!(
        response.status.as_u16(),
        409,
        "free revision after paid repricing"
    );
    assert!(original["revision"].is_string());
    assert_ne!(original["revision"], current["revision"]);
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
    assert!(
        !drain_until_marker(&mut f.peer, end)
            .await
            .iter()
            .any(start_frame)
    );
    let response = post(&paid, "repriced", &current).await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "reselected healthy paid control"
    );
    let end = marker(f, Uuid::now_v7());
    assert_eq!(starts(drain_until_marker(&mut f.peer, end).await).len(), 1);
}

#[tokio::test]
async fn native_http_free_start_rechecks_price_on_original_control() {
    let (mut g, _) = ready(testkit::db().await, "opencode").await;
    let f = &mut g.f;
    let mut free = f.hub.app().clone();
    free.release = ReleaseGates::tests_with_go_native_execution();
    free.registry = free_price_registry(f);
    let free = TestClient::in_process(router(free)).as_owner();
    let rows = inventory(&free).await;
    let body = start_body(f, model_choice(&rows, MODEL));
    let response = post(&free, "repriced-at-handoff", &body).await;
    assert_eq!(response.status.as_u16(), 201);
    // У HTTP и читателя Control один живой реестр пары, но разные снимки цены.
    let end = marker(f, Uuid::now_v7());
    assert!(
        !drain_until_marker(&mut f.peer, end)
            .await
            .iter()
            .any(start_frame)
    );
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
    let replay = post(&free, "repriced-at-handoff", &body).await;
    assert_eq!(response.body, replay.body);
    let end = marker(f, Uuid::now_v7());
    assert!(
        !drain_until_marker(&mut f.peer, end)
            .await
            .iter()
            .any(start_frame)
    );
}

#[tokio::test]
async fn native_http_free_choice_requires_live_activation_and_start_capabilities() {
    let mut g = free_fixture(testkit::db().await, "opencode").await;
    let f = &mut g.f;
    f.approve(MAIN.0).await;
    let owner = client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    assert!(
        model_choice(&inventory(&owner).await, FREE_MODEL)
            .get("revision")
            .is_none()
    );
    activate(f).await;
    let rows = inventory(&owner).await;
    let choice = model_choice(&rows, FREE_MODEL);
    assert_eq!(choice["status"], "known_free");
    let body = start_body(f, choice);

    sqlx::query("update quota_pair_lifecycle set polling_machine_id=null where owner_id=$1")
        .bind(f.scope().owner)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(
        model_choice(&inventory(&owner).await, FREE_MODEL)
            .get("revision")
            .is_none()
    );
    assert_eq!(post(&owner, "inactive", &body).await.status.as_u16(), 409);
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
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
    let disabled = client(f, ReleaseGates::tests_without_go_native_execution()).as_owner();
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

#[path = "link.rs"]
mod link;

#[path = "native_auto.rs"]
pub(super) mod native_auto;
