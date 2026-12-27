//! Один управляющий поток, две разные границы проверки исходного соединения.
use super::*;

async fn replacement(pool: PgPool, harness: &'static str) {
    let mut g = free_fixture(pool, harness).await;
    activate(&g.f).await;
    let approval = g.f.approve(MAIN.0).await;
    reading_now(&g.f).await;
    let owner = client(&g.f, ReleaseGates::tests_with_native_input_and_catalog()).as_owner();
    let before = inventory(&owner).await;
    let select = |model, status: &str| {
        let row = model_choice(&before, model);
        assert_eq!(row["status"], status);
        assert!(row["revision"].is_string());
        start_body(&g.f, row)
    };
    let paid = select(MODEL, "measured");
    let free = select(FREE_MODEL, "known_free");
    let original = control(&g.f);
    g.attach_replacement_data().await;
    let f = &mut g.f;
    assert_eq!(control(f), original);
    let after = inventory(&owner).await;
    let selectable = |model| {
        let row = model_choice(&after, model);
        row.get("revision").is_some()
            || matches!(row["status"].as_str(), Some("measured" | "known_free"))
    };
    let free_status = post(&owner, "stale-free", &free).await.status.as_u16();
    let paid_status = post(&owner, "stale-paid", &paid).await.status.as_u16();
    let end = marker(f, Uuid::now_v7());
    let frames = drain_until_marker(&mut f.peer, end).await;
    let delivered = frames.iter().filter(|frame| start_frame(frame)).count();
    assert_eq!(
        (
            selectable(FREE_MODEL),
            selectable(MODEL),
            free_status,
            paid_status,
            delivered,
            counts(f).await
        ),
        (false, false, 409, 409, 0, (0, 0, 0, 0, 0, 0, 0)),
        "replacement Data inherited free/paid choices, HTTP creation or Start delivery"
    );
    let req = request(f, approval.request_id, harness);
    assert!(reserve(f, &req).await.is_none());
}

#[tokio::test]
async fn replacement_blocks_pi() {
    replacement(testkit::db().await, "pi").await;
}

#[tokio::test]
async fn replacement_blocks_opencode() {
    replacement(testkit::db().await, "opencode").await;
}

#[tokio::test]
async fn no_input_readiness_blocks_both_prices() {
    let mut g = GrantFixture::new(
        testkit::db().await,
        &[CAPABILITY_INSTRUCTIONS_V1],
        None,
        |hello| {
            hello
                .optional_capabilities
                .retain(|cap| cap != CAPABILITY_GO_NATIVE_INPUT_READY_V1);
        },
    )
    .await;
    let f = &mut g.f;
    let mut report = start_report("pi");
    report.go_native_catalog.as_mut().unwrap().entries[0]
        .models
        .push(model(FREE_MODEL, &["low"], "low"));
    publish(&f.hub, &f.machine, &mut f.peer, report).await;
    activate(f).await;
    let approval = f.approve(MAIN.0).await;
    reading_now(f).await;
    let owner = client(f, ReleaseGates::tests_with_native_input_and_catalog()).as_owner();
    let rows = inventory(&owner).await;
    let ticket = reserve(f, &request(f, approval.request_id, "pi")).await;
    assert_eq!(
        (
            model_choice(&rows, FREE_MODEL).get("revision").is_some(),
            model_choice(&rows, MODEL).get("revision").is_some(),
            ticket.is_some()
        ),
        (false, false, false),
        "worker did not negotiate Input readiness"
    );
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
}

#[tokio::test]
async fn replacement_preserves_success_receipt_without_redelivery() {
    let (mut g, _) = ready(testkit::db().await, "pi").await;
    let owner = client(&g.f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    let body = selected(&g.f, &owner, "pi").await;
    let first = post(&owner, KEY, &body).await;
    assert_eq!(first.status.as_u16(), 201);
    let end = marker(&g.f, Uuid::now_v7());
    assert_eq!(
        starts(drain_until_marker(&mut g.f.peer, end).await).len(),
        1
    );
    g.attach_replacement_data().await;
    let replay = post(&owner, KEY, &body).await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(replay.body, first.body);
    let end = marker(&g.f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut g.f.peer, end).await).is_empty());
    assert_eq!(counts(&g.f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn replacement_before_start_yield_discards_queued_frame() {
    let (mut g, approval) = ready(testkit::db().await, "opencode").await;
    let req = request(&g.f, approval.request_id, "opencode");
    let ticket = reserve(&g.f, &req).await.unwrap();
    let pause =
        g.f.hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    ticket.enqueue().unwrap();
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    g.attach_replacement_data().await;
    let end = marker(&g.f, Uuid::now_v7());
    resume.send(()).unwrap();
    assert!(starts(drain_until_marker(&mut g.f.peer, end).await).is_empty());
}

async fn issued(pool: PgPool, harness: &'static str) -> (GrantFixture, pb::NativeGoCommandOutcome) {
    let (mut g, approval) = ready(pool, harness).await;
    let f = &mut g.f;
    let req = request(f, approval.request_id, harness);
    let ticket = reserve(f, &req).await.unwrap();
    let end_id = ticket.execution().execution_id;
    ticket.enqueue().unwrap();
    let end = marker(f, end_id);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let outcome = pb::NativeGoCommandOutcome {
        command_id: start.command_id,
        dispatch_attempt: start.dispatch_attempt,
        connection_id: f.peer.connection.to_string(),
        restore_generation: f.scope().restore.to_string(),
        kind: pb::NativeGoCommandOutcomeKind::Admitted as i32,
        reason: String::new(),
    };
    (g, outcome)
}

async fn send_outcome(f: &Fixture, outcome: pb::NativeGoCommandOutcome) {
    f.peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::NativeGoCommandOutcome(outcome)),
        })
        .await
        .unwrap();
}

async fn receipt(pool: PgPool, harness: &'static str, refresh: bool) {
    let (mut g, outcome) = issued(pool, harness).await;
    let f = &mut g.f;
    let original = control(f);
    if refresh {
        publish(&f.hub, &f.machine, &mut f.peer, start_report(harness)).await;
        assert_eq!(control(f).incarnation(), original.incarnation());
        assert_ne!(control(f), original);
    }
    send_outcome(f, outcome).await;
    let frames = heartbeat_until_ack(&mut f.peer, 111).await;
    assert!(!frames.iter().any(start_frame));
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
    let facts: i64 = sqlx::query_scalar("select count(*) from go_native_journal_facts")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(facts, 0);
}

#[tokio::test]
async fn current_outcome_keeps_control_open() {
    receipt(testkit::db().await, "pi", false).await;
}

#[tokio::test]
async fn delayed_pi_outcome_keeps_control_open() {
    receipt(testkit::db().await, "pi", true).await;
}

#[tokio::test]
async fn delayed_opencode_outcome_keeps_control_open() {
    receipt(testkit::db().await, "opencode", true).await;
}

#[tokio::test]
async fn unissued_attempt_after_refresh_closes_control() {
    let (mut g, mut outcome) = issued(testkit::db().await, "pi").await;
    let f = &mut g.f;
    publish(&f.hub, &f.machine, &mut f.peer, start_report("pi")).await;
    outcome.dispatch_attempt += 1;
    reject_outcome(f, outcome).await;
}

#[tokio::test]
async fn reused_connection_cannot_acknowledge_old_incarnation() {
    let (mut g, outcome) = issued(testkit::db().await, "pi").await;
    let original = control(&g.f);
    let mut offers = GRANT_OFFERS.to_vec();
    offers.push(CAPABILITY_INSTRUCTIONS_V1);
    g.f.peer =
        g.f.peer
            .reconnect_reusing_id(&g.f.hub, &g.f.machine, &offers)
            .await;
    let f = &mut g.f;
    publish(&f.hub, &f.machine, &mut f.peer, start_report("pi")).await;
    assert_eq!(f.peer.connection.to_string(), outcome.connection_id);
    assert_ne!(control(f).incarnation(), original.incarnation());
    reject_outcome(f, outcome).await;
}

async fn reject_outcome(f: &mut Fixture, outcome: pb::NativeGoCommandOutcome) {
    send_outcome(f, outcome).await;
    let error = timeout(WAIT, async {
        loop {
            match f.peer.down.message().await {
                Err(status) => break status,
                Ok(Some(_)) => {}
                Ok(None) => panic!("missing rejection"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "capability_missing");
}

#[tokio::test]
async fn refresh_blocks_unissued_start_on_same_control() {
    let (mut g, approval) = ready(testkit::db().await, "opencode").await;
    let f = &mut g.f;
    let req = request(f, approval.request_id, "opencode");
    let ticket = reserve(f, &req).await.unwrap();
    publish(&f.hub, &f.machine, &mut f.peer, start_report("opencode")).await;
    assert!(matches!(
        ticket.enqueue(),
        Err(canterlot_hub::session::NativeCommandEnqueueError::StaleScope)
    ));
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
}
