use super::*;
use axum::http::Method;
use canterlot_hub::{http::router, testkit::TestClient};
use serde_json::{Value, json};

use super::cancellation::{Boundary, KEY, cancel_request, receipts};

#[path = "owner_input/turns.rs"]
mod turns;

#[path = "delegate.rs"]
mod delegate;
#[path = "schedule.rs"]
mod schedule;

const TEXT: &str = "Synthetic owner input";

struct OwnerInput {
    worker: GrantFixture,
    conversation: Uuid,
    execution: Uuid,
    start_operation: Uuid,
    start: pb::Command,
}

impl OwnerInput {
    async fn start(pool: PgPool, harness: &'static str) -> Self {
        let hub = testkit::spawn_test_hub_with(
            pool.clone(),
            TestHubOptions {
                http: Some(testkit::test_http_config()),
                test_go_native_execution: true,
                ..Default::default()
            },
        )
        .await;
        let machine = machines::add(&pool, hub.installation.owner_id, "synthetic")
            .await
            .unwrap();
        let (peer, data_tx, data_down, data_hello) =
            open_grant_peer(&hub, &machine, &[CAPABILITY_INSTRUCTIONS_V1], None, |_| {}).await;
        let mut f = Fixture {
            pool,
            hub,
            machine,
            peer,
        };
        publish(&f.hub, &f.machine, &mut f.peer, start_report(harness)).await;
        activate(&f).await;
        let approval = f.approve(MAIN.0).await;
        reading_now(&f).await;
        let req = request(&f, approval.request_id, harness);
        let ticket = reserve(&f, &req).await.expect("original Start reservation");
        let conversation = ticket.conversation();
        let execution = ticket.execution().execution_id;
        ticket.enqueue().unwrap();
        let end = marker(&f, execution);
        let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
            .try_into()
            .expect("exactly one original Start on Control");
        Self {
            worker: GrantFixture {
                f,
                data_tx: Some(data_tx),
                _data_down: data_down,
                data_hello,
            },
            conversation,
            execution,
            start_operation: req.operation_id,
            start,
        }
    }

    async fn establish(&mut self) {
        self.establish_with_launch(launch_body(self.execution))
            .await;
    }

    async fn establish_with_launch(&mut self, launch: Vec<Body>) {
        let last = launch.len() as u64;
        let f = &mut self.worker.f;
        let cj: Uuid = f.peer.journal.parse().unwrap();
        // Запрос отчёта ранее синхронизирован пустой пачкой CJ, поэтому первая запись ещё свободна.
        f.peer
            .tx
            .send(pb::ControlUp {
                msg: Some(Up::CjRecords(batch(
                    cj,
                    vec![stored_body(&self.start.command_id, 1)],
                ))),
            })
            .await
            .unwrap();
        loop {
            if matches!(next_down(&mut f.peer).await.msg,
                Some(pb::control_down::Msg::CjAck(ack)) if ack.journal_id == cj.to_string() && ack.up_to_seq == 1)
            {
                break;
            }
        }
        let sj = Uuid::now_v7();
        self.worker
            .data_tx
            .as_ref()
            .unwrap()
            .send(pb::DataUp {
                msg: Some(pb::data_up::Msg::SjRecords(batch(sj, launch))),
            })
            .await
            .unwrap();
        let ack = timeout(WAIT, self.worker._data_down.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(ack.msg,
            Some(pb::data_down::Msg::SjAck(ack)) if ack.journal_id == sj.to_string() && ack.up_to_seq == last));
        let mut tx = f.pool.begin().await.unwrap();
        assert!(
            testkit::native_start_established_in_tx(
                &mut tx,
                &f.hub.registry,
                control(f),
                testkit::NativeOperationKey {
                    conversation: self.conversation,
                    operation_id: self.start_operation,
                    command: &self.start,
                },
                &LimitsConfig::default(),
            )
            .await
            .unwrap(),
            "authenticated CJ and SJ establish the exact Start"
        );
        tx.rollback().await.unwrap();
    }

    fn client(&self, release: ReleaseGates) -> TestClient {
        let mut app = self.worker.f.hub.app().clone();
        app.release = release;
        TestClient::in_process(router(app))
    }

    fn url(&self, endpoint: &str) -> String {
        format!("/api/v1/conversations/{}/{endpoint}", self.conversation)
    }

    async fn counts(&self) -> (i64, i64, i64, i64, i64) {
        sqlx::query_as(
            "select (select count(*) from inputs where conversation_id=$1),
                    (select count(*) from go_native_reservations where conversation_id=$1 and not start_anchor),
                    (select count(*) from quota_turn_assignments a join inputs i on i.command_id=a.turn_id where i.conversation_id=$1),
                    (select count(*) from go_native_transfer_intents t join inputs i on i.command_id=t.command_id where i.conversation_id=$1),
                    (select count(*) from events where conversation_id=$1 and kind='input_queued')",
        )
        .bind(self.conversation)
        .fetch_one(&self.worker.f.pool)
        .await
        .unwrap()
    }

    async fn put_draft(&self, client: &TestClient, text: &str) {
        let path = self.url("draft");
        let revision = client
            .send(Method::GET, &path, None, None)
            .await
            .json::<Value>()["revision"]
            .clone();
        let response = client
            .send(
                Method::PUT,
                &path,
                None,
                Some(json!({"text": text, "base_revision": revision, "device_id": "phone"})),
            )
            .await;
        assert_eq!(response.status.as_u16(), 200);
    }

    async fn assert_no_input_frame(&mut self) {
        let end = marker(&self.worker.f, self.execution);
        assert!(
            drain_until_marker(&mut self.worker.f.peer, end)
                .await
                .into_iter()
                .all(|frame| !is_input_frame(frame.msg.as_ref()))
        );
    }

    async fn probe(&mut self) -> pb::GoNativeInputProbe {
        let peer = &mut self.worker.f.peer;
        loop {
            let frame = next_down(peer).await;
            if let Some(pb::control_down::Msg::GoNativeInputProbe(probe)) = frame.msg {
                return probe;
            }
            assert!(!is_input_frame(frame.msg.as_ref()));
        }
    }

    async fn ready(&mut self, probe: &pb::GoNativeInputProbe) -> String {
        let peer = &mut self.worker.f.peer;
        let offer = Uuid::now_v7().to_string();
        peer.tx
            .send(pb::ControlUp {
                msg: Some(Up::GoNativeInputReadinessReply(
                    pb::GoNativeInputReadinessReply {
                        go_native_input_reconcile_v1: None,
                        correlation: Some(probe.clone()),
                        status: pb::GoNativeInputReadinessStatus::ProbeReady as i32,
                        offer_id: offer.clone(),
                    },
                )),
            })
            .await
            .unwrap();
        offer
    }

    async fn deliver(&mut self) -> pb::GoNativeInputDelivery {
        let probe = self.probe().await;
        let offer = self.ready(&probe).await;
        let peer = &mut self.worker.f.peer;
        loop {
            let frame = next_down(peer).await;
            if let Some(pb::control_down::Msg::GoNativeInputDelivery(delivery)) = frame.msg {
                assert_eq!(delivery.correlation.as_ref(), Some(&probe));
                assert_eq!(delivery.offer_id, offer);
                return delivery;
            }
            assert!(!is_input_frame(frame.msg.as_ref()));
        }
    }
}

fn is_input_frame(message: Option<&pb::control_down::Msg>) -> bool {
    matches!(
        message,
        Some(
            pb::control_down::Msg::GoNativeInputDelivery(_)
                | pb::control_down::Msg::GoNativeInputProbe(_)
                | pb::control_down::Msg::Command(pb::Command {
                    kind: Some(
                        pb::command::Kind::GoNativeInput(_)
                            | pb::command::Kind::DeliverInput(_)
                            | pb::command::Kind::GoInput(_)
                    ),
                    ..
                })
        )
    )
}

pub(super) fn batch(journal: Uuid, bodies: Vec<Body>) -> pb::JournalRecords {
    pb::JournalRecords {
        journal_id: journal.to_string(),
        records: (1..)
            .zip(bodies)
            .map(|(seq, body)| pb::JournalRecord {
                seq,
                body: Some(pb::RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

fn body(text: &str) -> Value {
    json!({"content":[{"type":"text","text":text}], "device_id":"phone"})
}

async fn delivered(harness: &'static str, pool: PgPool) {
    let mut native = OwnerInput::start(pool, harness).await;
    native.establish().await;
    let client = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    native.put_draft(&client, TEXT).await;
    let path = native.url("inputs");
    let (a, b) = tokio::join!(
        client.send(Method::POST, &path, Some("paid-input"), Some(body(TEXT))),
        client.send(Method::POST, &path, Some("paid-input"), Some(body(TEXT))),
    );
    assert_eq!(
        a.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&a.body)
    );
    assert_eq!(b.status.as_u16(), 201);
    let response = a.json::<Value>();
    assert_eq!(response, b.json::<Value>());
    assert_eq!(response["input_seq"], 1);
    assert_eq!(response["state"], "queued");
    assert_eq!(response["go_account"], MAIN.1);
    assert_eq!(response["go_confirmed"], true);
    let delivery = native.deliver().await;
    let request_id: Uuid = delivery
        .correlation
        .as_ref()
        .unwrap()
        .request_id
        .parse()
        .unwrap();
    let offer_id: Uuid = delivery.offer_id.parse().unwrap();
    let command = delivery.command.unwrap();
    assert_eq!(command.command_id, response["command_id"].as_str().unwrap());
    assert_eq!(command.execution_id, native.execution.to_string());
    assert_eq!(command.execution_generation, 1);
    assert_eq!(command.dispatch_attempt, 1);
    let Some(pb::command::Kind::GoNativeInput(input)) = command.kind else {
        panic!("one native Input wrapper expected");
    };
    let Some(pb::command::Kind::GoNativeStart(start)) = &native.start.kind else {
        unreachable!();
    };
    assert_eq!(input.binding, start.binding);
    let input = input.input.unwrap();
    assert_eq!(input.input_id, response["input_id"].as_str().unwrap());
    assert_eq!(input.conversation_id, native.conversation.to_string());
    assert_eq!(
        input.content,
        vec![ContentBlock::Text { text: TEXT.into() }.to_proto()]
    );
    assert!(input.settings.is_none());
    assert!(input.merge_branches.is_empty());
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    let turn: (String, String, String, String) = sqlx::query_as(
        "select account,billing,state,harness from quota_turn_assignments where turn_id=$1",
    )
    .bind(command.command_id.parse::<Uuid>().unwrap())
    .fetch_one(&native.worker.f.pool)
    .await
    .unwrap();
    assert_eq!(
        turn,
        (
            MAIN.1.into(),
            "paid".into(),
            "assigned".into(),
            harness.into()
        )
    );

    let issued: (Uuid, Uuid, Uuid, Option<i16>) = sqlx::query_as(
        "select t.issuance_id,p.request_id,t.connection_id,p.proof_version
           from go_native_transfer_intents t join go_native_input_probes p using(issuance_id)
          where t.command_id=$1",
    )
    .bind(command.command_id.parse::<Uuid>().unwrap())
    .fetch_one(&native.worker.f.pool)
    .await
    .unwrap();
    assert_eq!(
        issued,
        (offer_id, request_id, native.worker.f.peer.connection, None)
    );

    let draft_path = native.url("draft");
    assert_eq!(
        client
            .send(Method::GET, &draft_path, None, None)
            .await
            .json::<Value>()["text"],
        ""
    );
    let last_draft: Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='draft_changed'
         order by scope_seq desc limit 1",
    )
    .bind(native.conversation)
    .fetch_one(&native.worker.f.pool)
    .await
    .unwrap();
    assert_eq!(last_draft["text"], "");
    assert_eq!(last_draft["device_id"], "phone");

    native.put_draft(&client, "Synthetic next draft").await;
    let competing = client
        .send(Method::POST, &path, Some("competing"), Some(body(TEXT)))
        .await;
    assert_eq!(competing.status.as_u16(), 409);
    assert_eq!(
        competing.json::<Value>()["error"]["details"]["reason"],
        "run_in_progress"
    );
    sqlx::query("update queue_state set closed=true where conversation_id=$1")
        .bind(native.conversation)
        .execute(&native.worker.f.pool)
        .await
        .unwrap();
    assert_eq!(
        client
            .send(Method::POST, &path, Some("paid-input"), Some(body(TEXT)))
            .await
            .json::<Value>(),
        response
    );
    sqlx::query("delete from idempotency_keys where owner_id=$1 and key='paid-input'")
        .bind(native.worker.f.scope().owner)
        .execute(&native.worker.f.pool)
        .await
        .unwrap();
    assert_eq!(
        client
            .send(Method::POST, &path, Some("paid-input"), Some(body(TEXT)))
            .await
            .json::<Value>(),
        response
    );
    assert_eq!(
        client
            .send(
                Method::POST,
                &path,
                Some("paid-input"),
                Some(body("Different text"))
            )
            .await
            .status
            .as_u16(),
        409
    );
    assert_eq!(
        client
            .send(Method::GET, &draft_path, None, None)
            .await
            .json::<Value>()["text"],
        "Synthetic next draft"
    );
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_pi_delivers_once() {
    delivered("pi", testkit::db().await).await;
}

#[tokio::test]
async fn owner_input_http_opencode_delivers_once() {
    delivered("opencode", testkit::db().await).await;
}

async fn cancel_input(pool: PgPool, harness: &'static str, boundary: Boundary) {
    let mut native = OwnerInput::start(pool, harness).await;
    native.establish().await;
    let client = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    let path = native.url("inputs");
    native.put_draft(&client, TEXT).await;
    let post = |text| client.send(Method::POST, &path, Some(KEY), Some(body(text)));
    cancel_request(&native.worker.f, post(TEXT), boundary).await;
    if boundary == Boundary::BeforeReceiptRollback {
        assert!(receipts(&native.worker.f).await.is_empty());
        assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
        native.assert_no_input_frame().await;
        // При откате запрос с тем же ключом ещё не принят.
        assert_eq!(post(TEXT).await.status.as_u16(), 201);
    }

    let [saved]: [Value; 1] = receipts(&native.worker.f)
        .await
        .try_into()
        .expect("one durable Input receipt");
    assert_eq!(saved["input_seq"], 1);
    assert_eq!(saved["state"], "queued");
    assert_eq!(saved["go_account"], MAIN.1);
    assert_eq!(saved["go_confirmed"], true);
    let delivery = native.deliver().await;
    let probe = delivery.correlation.unwrap();
    let command = delivery.command.unwrap();
    assert_eq!(command.command_id, saved["command_id"].as_str().unwrap());
    assert_eq!(command.execution_id, native.execution.to_string());
    let Some(pb::command::Kind::GoNativeInput(input)) = command.kind else {
        panic!("ordinary Input fallback after cancellation");
    };
    let Some(pb::command::Kind::GoNativeStart(start)) = &native.start.kind else {
        unreachable!()
    };
    assert_eq!(input.binding, start.binding);
    let input = input.input.unwrap();
    assert_eq!(input.input_id, saved["input_id"].as_str().unwrap());
    assert_eq!(input.conversation_id, native.conversation.to_string());
    assert_eq!(
        input.content,
        vec![ContentBlock::Text { text: TEXT.into() }.to_proto()]
    );
    let original: (Value, Uuid, Uuid, String) = sqlx::query_as(
        "select i.owner_response,t.connection_id,p.request_id,a.billing
           from inputs i
           join go_native_transfer_intents t using(command_id)
           join go_native_input_probes p using(issuance_id)
           join quota_turn_assignments a on a.turn_id=i.command_id
           where i.id=$1 and i.command_id=$2",
    )
    .bind(input.input_id.parse::<Uuid>().unwrap())
    .bind(command.command_id.parse::<Uuid>().unwrap())
    .fetch_one(&native.worker.f.pool)
    .await
    .unwrap();
    assert_eq!(
        original,
        (
            saved.clone(),
            native.worker.f.scope().control,
            probe.request_id.parse().unwrap(),
            "paid".into()
        )
    );

    let replay = post(TEXT).await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(replay.json::<Value>(), saved);
    let conflict = post("Different synthetic text").await;
    assert_eq!(conflict.status.as_u16(), 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    assert_eq!(receipts(&native.worker.f).await, vec![saved]);
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_opencode_commit_survives_cancellation() {
    cancel_input(testkit::db().await, "opencode", Boundary::Commit).await;
}

#[tokio::test]
async fn owner_input_http_pi_commit_survives_cancellation() {
    cancel_input(testkit::db().await, "pi", Boundary::Commit).await;
}

#[tokio::test]
async fn owner_input_http_cancelled_before_receipt_allows_fresh_retry() {
    cancel_input(testkit::db().await, "pi", Boundary::BeforeReceiptRollback).await;
}

#[tokio::test]
async fn owner_input_http_release_off_does_not_fall_through() {
    let mut native = OwnerInput::start(testkit::db().await, "pi").await;
    native.establish().await;
    let release = native
        .client(ReleaseGates::tests_without_go_native_execution())
        .as_owner();
    let result = release
        .send(
            Method::POST,
            &native.url("inputs"),
            Some("release-off"),
            Some(body(TEXT)),
        )
        .await;
    assert_eq!(result.status.as_u16(), 409);
    assert_eq!(
        result.json::<Value>()["error"]["code"],
        "capability_missing"
    );
    assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_refuses_missing_start_evidence() {
    let mut native = OwnerInput::start(testkit::db().await, "opencode").await;
    let client = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    let result = client
        .send(
            Method::POST,
            &native.url("inputs"),
            Some("unproven"),
            Some(body(TEXT)),
        )
        .await;
    assert_eq!(result.status.as_u16(), 409);
    assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_refuses_replaced_data_under_original_control() {
    let mut native = OwnerInput::start(testkit::db().await, "pi").await;
    native.establish().await;
    native.worker.attach_replacement_data().await;
    let client = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    let result = client
        .send(
            Method::POST,
            &native.url("inputs"),
            Some("replaced-data"),
            Some(body(TEXT)),
        )
        .await;
    assert_eq!(
        result.status.as_u16(),
        409,
        "replacement Data inherited admission for the original Start"
    );
    assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_refuses_fresh_key_while_prior_assignment_is_uncertain() {
    let mut native = OwnerInput::start(testkit::db().await, "pi").await;
    native.establish().await;
    let client = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    let path = native.url("inputs");
    let first = client
        .send(Method::POST, &path, Some("uncertain"), Some(body(TEXT)))
        .await;
    assert_eq!(first.status.as_u16(), 201);
    let delivered = native.deliver().await.command.unwrap();
    let peer = &mut native.worker.f.peer;
    let mut records = batch(
        peer.journal.parse().unwrap(),
        vec![Body::CommandRejected(pb::CommandRejected {
            command_id: delivered.command_id.clone(),
            dispatch_attempt: delivered.dispatch_attempt,
            reason: "synthetic rejection".into(),
        })],
    );
    records.records[0].seq = 2;
    peer.tx
        .send(pb::ControlUp {
            msg: Some(Up::CjRecords(records)),
        })
        .await
        .unwrap();
    loop {
        let frame = next_down(peer).await;
        assert!(!is_input_frame(frame.msg.as_ref()));
        if matches!(frame.msg, Some(pb::control_down::Msg::CjAck(ack))
            if ack.journal_id == peer.journal && ack.up_to_seq == 2)
        {
            break;
        }
    }

    let f = &native.worker.f;
    let state: (String, String, String) = sqlx::query_as(
        "select i.state,a.state,q.run_slot from inputs i
           join quota_turn_assignments a on a.turn_id=i.command_id
           join queue_state q on q.conversation_id=i.conversation_id
          where i.command_id=$1",
    )
    .bind(delivered.command_id.parse::<Uuid>().unwrap())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        state,
        ("rejected".into(), "uncertain".into(), "free".into())
    );
    assert!(matches!(f.eligible(MAIN.0).await, Eligibility::Fresh(_)));
    let next = client
        .send(
            Method::POST,
            &path,
            Some("after-uncertain"),
            Some(body("Another synthetic message")),
        )
        .await;
    assert_eq!(
        next.status.as_u16(),
        409,
        "a prior uncertain paid assignment still blocks a fresh key"
    );
    assert_eq!(
        client
            .send(Method::POST, &path, Some("uncertain"), Some(body(TEXT)))
            .await
            .json::<Value>(),
        first.json::<Value>(),
    );
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_requires_authentication() {
    let mut native = OwnerInput::start(testkit::db().await, "pi").await;
    native.establish().await;
    let anonymous = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner()
        .without_header("cookie");
    assert_eq!(
        anonymous
            .send(
                Method::POST,
                &native.url("inputs"),
                Some("anonymous"),
                Some(body(TEXT))
            )
            .await
            .status
            .as_u16(),
        401
    );
    assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_refuses_unsupported_and_stopped_input() {
    let mut native = OwnerInput::start(testkit::db().await, "pi").await;
    native.establish().await;
    let client = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    let path = native.url("inputs");
    native.put_draft(&client, TEXT).await;
    for (field, value) in [
        ("attachment_ids", json!([Uuid::now_v7()])),
        ("retry_of", json!(Uuid::now_v7())),
        ("go_intent", json!({"kind":"auto"})),
        (
            "go_intent",
            json!({"kind":"explicit","account":"another-source"}),
        ),
    ] {
        let mut input = body(TEXT);
        input[field] = value;
        let result = client
            .send(Method::POST, &path, Some("unsupported"), Some(input))
            .await;
        assert!(
            result.status.is_client_error(),
            "{field}: {}",
            result.status
        );
        assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    }
    sqlx::query("update executions set owner_stop_requested=true where id=$1")
        .bind(native.execution)
        .execute(&native.worker.f.pool)
        .await
        .unwrap();
    let result = client
        .send(Method::POST, &path, Some("at-stop"), Some(body(TEXT)))
        .await;
    assert_eq!(result.status.as_u16(), 409);
    assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    assert_eq!(
        client
            .send(Method::GET, &native.url("draft"), None, None)
            .await
            .json::<Value>()["text"],
        TEXT
    );
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_hides_foreign_conversation() {
    let mut native = OwnerInput::start(testkit::db().await, "opencode").await;
    native.establish().await;
    let mut app = native.worker.f.hub.app().clone();
    app.installation.owner_id = Uuid::now_v7();
    sqlx::query("insert into owners (id) values ($1)")
        .bind(app.installation.owner_id)
        .execute(&app.pool)
        .await
        .unwrap();
    testkit::seed_test_session(&app.pool, app.installation.owner_id).await;
    let other = TestClient::in_process(router(app)).as_owner();
    let result = other
        .send(
            Method::POST,
            &native.url("inputs"),
            Some("foreign"),
            Some(body(TEXT)),
        )
        .await;
    assert_eq!(result.status.as_u16(), 404);
    assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    native.assert_no_input_frame().await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn owner_input_http_rechecks_settings_before_control_yield() {
    use canterlot_hub::fault_injection::Point;

    let mut native = OwnerInput::start(testkit::db().await, "pi").await;
    native.establish().await;
    let client = native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    let path = native.url("inputs");
    let posted = client
        .send(Method::POST, &path, Some("pre-yield"), Some(body(TEXT)))
        .await;
    assert_eq!(posted.status.as_u16(), 201);
    let probe = native.probe().await;
    let blocked = native
        .worker
        .f
        .hub
        .faults
        .pause_next(Point::BeforeCommandSend);
    native.ready(&probe).await;
    let resume = timeout(WAIT, blocked).await.unwrap().unwrap();
    let before = native.counts().await;
    sqlx::query("update conversations set permission_mode='changed' where id=$1")
        .bind(native.conversation)
        .execute(&native.worker.f.pool)
        .await
        .unwrap();
    let end = marker(&native.worker.f, native.execution);
    resume.send(()).unwrap();
    assert!(
        drain_until_marker(&mut native.worker.f.peer, end)
            .await
            .into_iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    assert_eq!(before, (1, 1, 1, 1, 1));
    assert_eq!(native.counts().await, before);
    assert_eq!(
        client
            .send(Method::POST, &path, Some("pre-yield"), Some(body(TEXT)))
            .await
            .json::<Value>(),
        posted.json::<Value>(),
    );
}
