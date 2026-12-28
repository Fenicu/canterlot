use super::*;
#[path = "start_producer/cancellation.rs"]
mod cancellation;
#[path = "start_producer/owner_input.rs"]
mod owner_input;
use canterlot_hub::session::CAPABILITY_INSTRUCTIONS_V1;
use testkit::{NativeStartRequest, NativeStartTicket};

fn start_report(harness: &str) -> pb::MachineReport {
    let mut report = report(
        "start-producer",
        Some(declarations()),
        Some(pb::GoNativeCatalog {
            entries: vec![entry(
                MAIN.0,
                harness,
                0,
                MAIN.1,
                pb::GoCatalogState::Ready,
                vec![model(MODEL, &["low", "default"], "default")],
            )],
            ..catalog()
        }),
    );
    report.harnesses.push(pb::HarnessInfo {
        harness: harness.into(),
        title: "Synthetic harness".into(),
        permission_modes: vec!["bypass".into()],
        ..Default::default()
    });
    report
}

async fn ready(pool: PgPool, harness: &str) -> (GrantFixture, ApprovalReceipt) {
    let mut g = GrantFixture::new(pool, &[CAPABILITY_INSTRUCTIONS_V1], None, |_| {}).await;
    publish(&g.f.hub, &g.f.machine, &mut g.f.peer, start_report(harness)).await;
    activate(&g.f).await;
    let receipt = g.f.approve(MAIN.0).await;
    reading_now(&g.f).await;
    (g, receipt)
}

fn request(
    f: &Fixture,
    approval_request_id: Uuid,
    harness: &'static str,
) -> NativeStartRequest<'static> {
    NativeStartRequest {
        scope: f.scope(),
        operation_id: Uuid::now_v7(),
        approval_request_id,
        profile: MAIN.0,
        harness,
        model: MODEL,
        effort: if harness == "pi" { "low" } else { "default" },
        permission_mode: "bypass",
        workdir: "/tmp/synthetic",
    }
}

async fn reserve(f: &Fixture, request: &NativeStartRequest<'_>) -> Option<NativeStartTicket> {
    testkit::reserve_native_start(
        &f.pool,
        &f.hub.registry,
        ReleaseGates::tests_with_go_native_execution(),
        request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

fn marker(f: &Fixture, execution: Uuid) -> Uuid {
    let (id, frame) = ordinary_marker(execution);
    f.hub
        .registry
        .command_sender(f.machine.machine_id)
        .unwrap()
        .try_send(frame)
        .unwrap();
    id
}

fn starts(frames: Vec<pb::ControlDown>) -> Vec<pb::Command> {
    frames
        .into_iter()
        .filter_map(|frame| match frame.msg {
            Some(pb::control_down::Msg::Command(command))
                if matches!(command.kind, Some(pb::command::Kind::GoNativeStart(_))) =>
            {
                Some(command)
            }
            _ => None,
        })
        .collect()
}

async fn counts(f: &Fixture) -> (i64, i64, i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "select (select count(*) from conversations where owner_id=$1),
                (select count(*) from executions e join conversations c on c.id=e.conversation_id where c.owner_id=$1),
                (select count(*) from commands where machine_id=$2 and kind in ('go_native_start','start_execution','go_start')),
                (select count(*) from go_native_reservations where owner_id=$1),
                (select count(*) from go_native_transfer_intents i join commands c on c.id=i.command_id where c.machine_id=$2),
                (select count(*) from quota_turn_assignments where owner_id=$1),
                (select count(*) from go_chat_bindings where owner_id=$1)",
    )
    .bind(f.scope().owner)
    .bind(f.scope().machine)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn observes_one_start(pool: PgPool, harness: &'static str) {
    let (mut g, receipt) = ready(pool, harness).await;
    let f = &mut g.f;
    let req = request(f, receipt.request_id, harness);
    // Обе попытки используют один выбор. Только первая фиксация даёт билет.
    let (a, b) = tokio::join!(reserve(f, &req), reserve(f, &req));
    let ticket = match (a, b) {
        (Some(ticket), None) | (None, Some(ticket)) => ticket,
        _ => panic!("exactly one invocation must reserve a native Start"),
    };
    let (conversation, execution, command_id) = (
        ticket.conversation(),
        ticket.execution().execution_id,
        ticket.execution().command_id,
    );
    assert!(reserve(f, &req).await.is_none());
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
    ticket.enqueue().unwrap();
    let end = marker(f, execution);
    let frames = starts(drain_until_marker(&mut f.peer, end).await);
    let [command] = frames.as_slice() else {
        panic!("expected exactly one native Start on authenticated Control");
    };
    assert_eq!(command.command_id, command_id.to_string());
    assert_eq!(command.execution_id, execution.to_string());
    assert_eq!(command.execution_generation, 1);
    assert_eq!(command.dispatch_attempt, 1);
    let Some(pb::command::Kind::GoNativeStart(body)) = &command.kind else {
        unreachable!()
    };
    let start = body.start.as_ref().unwrap();
    let binding = body.binding.as_ref().unwrap();
    assert_eq!(start.conversation_id, conversation.to_string());
    assert_eq!(
        (&*start.harness, &*start.model, &*start.workdir),
        (harness, MODEL, req.workdir)
    );
    assert_eq!(
        (&*start.permission_mode, &*start.effort),
        (req.permission_mode, req.effort)
    );
    assert_eq!(start.instructions.as_ref().unwrap().mode, "clean");
    assert!(
        start.native_conversation_id.is_empty()
            && start.fork_recipe.is_none()
            && start.worktree.is_none()
    );
    assert_eq!(
        (&*binding.profile_name, &*binding.usage_source),
        (MAIN.0, MAIN.1)
    );
    assert_eq!(binding.approval_request_id, receipt.request_id.to_string());
    assert_eq!(binding.target_machine_id, f.scope().machine.to_string());
    assert_eq!(binding.restore_generation, f.scope().restore.to_string());
    assert_eq!(binding.pricing, pb::GoPricing::Paid as i32);
    let persisted: (String, String, Vec<u8>, Uuid, Uuid) = sqlx::query_as(
        "select c.delivery_state,c.payload->>'native_command',r.binding,r.operation_id,i.connection_id
           from commands c join go_native_reservations r on r.command_id=c.id
           join go_native_transfer_intents i on i.command_id=c.id where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        persisted,
        (
            "native_reserved".into(),
            STANDARD.encode(command.encode_to_vec()),
            binding.encode_to_vec(),
            req.operation_id,
            f.scope().control
        )
    );
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        !testkit::native_start_established_in_tx(
            &mut tx,
            &f.hub.registry,
            control(f),
            testkit::NativeOperationKey {
                conversation,
                operation_id: req.operation_id,
                command
            },
            &LimitsConfig::default(),
        )
        .await
        .unwrap(),
        "sending Start alone must leave Input ineligible"
    );
    tx.rollback().await.unwrap();

    f.hub
        .registry
        .command_sender(f.machine.machine_id)
        .unwrap()
        .try_send(pb::ControlDown {
            msg: Some(pb::control_down::Msg::Command(command.clone())),
        })
        .unwrap();
    let end = marker(f, execution);
    assert!(
        starts(drain_until_marker(&mut f.peer, end).await).is_empty(),
        "an exact persisted Start cannot be sent through the ordinary queue"
    );
}

#[tokio::test]
async fn start_producer_opencode() {
    observes_one_start(testkit::db().await, "opencode").await;
}

#[tokio::test]
async fn start_producer_pi() {
    observes_one_start(testkit::db().await, "pi").await;
}

#[tokio::test]
async fn start_producer_disabled_and_unapproved_leave_no_work() {
    let pool = testkit::db().await;
    let (mut g, receipt) = ready(pool, "pi").await;
    let f = &mut g.f;
    let approved = request(f, receipt.request_id, "pi");
    let proof = active_binding(f, &receipt).await;
    assert!(
        proves(f, &proof).await,
        "control: approved choice has live paid proof"
    );
    assert!(
        testkit::reserve_native_start(
            &f.pool,
            &f.hub.registry,
            ReleaseGates::tests_without_go_native_execution(),
            &approved,
            &LimitsConfig::default()
        )
        .await
        .unwrap()
        .is_none()
    );
    let mut unapproved = approved;
    unapproved.approval_request_id = Uuid::now_v7();
    assert!(reserve(f, &unapproved).await.is_none());
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
}

#[tokio::test]
async fn start_producer_discards_ticket_for_replaced_binding() {
    let pool = testkit::db().await;
    let (mut g, receipt) = ready(pool, "pi").await;
    let f = &mut g.f;
    let req = request(f, receipt.request_id, "pi");
    let ticket = reserve(f, &req).await.expect("original Start ticket");
    let execution = ticket.execution().execution_id;
    let mut replacement = start_report("pi");
    replacement.go_native_catalog.as_mut().unwrap().entries[0].native_revision =
        Uuid::now_v7().to_string();
    publish(&f.hub, &f.machine, &mut f.peer, replacement).await;
    assert!(matches!(
        ticket.enqueue(),
        Err(canterlot_hub::session::NativeCommandEnqueueError::StaleScope)
    ));
    assert!(reserve(f, &req).await.is_none());
    let end = marker(f, execution);
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[tokio::test]
async fn start_producer_discards_ticket_for_superseded_control() {
    let pool = testkit::db().await;
    let (g, receipt) = ready(pool, "opencode").await;
    let req = request(&g.f, receipt.request_id, "opencode");
    let original_incarnation = control(&g.f).incarnation();
    let ticket = reserve(&g.f, &req).await.expect("original Start ticket");
    let execution = ticket.execution().execution_id;
    let Fixture {
        pool,
        hub,
        machine,
        peer,
    } = g.f;
    let mut peer = peer
        .reconnect_reusing_id(
            &hub,
            &machine,
            &[PILOT, V1, NATIVE, CAPABILITY_INSTRUCTIONS_V1],
        )
        .await;
    assert!(
        !peer
            .accepted
            .iter()
            .any(|cap| cap == CAPABILITY_GO_NATIVE_EXECUTION_V1)
    );
    publish(&hub, &machine, &mut peer, start_report("opencode")).await;
    let mut f = Fixture {
        pool,
        hub,
        machine,
        peer,
    };
    assert_eq!(f.scope().control, req.scope.control);
    assert_ne!(control(&f).incarnation(), original_incarnation);
    assert!(matches!(
        ticket.enqueue(),
        Err(canterlot_hub::session::NativeCommandEnqueueError::StaleScope)
    ));
    let new_request = request(&f, receipt.request_id, "opencode");
    assert!(reserve(&f, &new_request).await.is_none());
    let end = marker(&f, execution);
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert_eq!(counts(&f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[cfg(feature = "fault-injection")]
async fn stop_or_close_at_dequeue(pool: PgPool, close: bool) {
    use canterlot_hub::fault_injection::Point;

    let (mut g, receipt) = ready(pool, "pi").await;
    let f = &mut g.f;
    let req = request(f, receipt.request_id, "pi");
    let ticket = reserve(f, &req).await.expect("original Start ticket");
    let (conversation, execution) = (ticket.conversation(), ticket.execution().execution_id);
    let paused = f.hub.faults.pause_next(Point::BeforeCommandSend);
    ticket.enqueue().unwrap();
    let release = timeout(WAIT, paused).await.unwrap().unwrap();
    if close {
        let changed = sqlx::query("update queue_state set closed=true where conversation_id=$1")
            .bind(conversation)
            .execute(&f.pool)
            .await
            .unwrap();
        assert_eq!(changed.rows_affected(), 1);
    } else {
        let result = request_stop_execution(
            &f.pool,
            f.scope().owner,
            conversation,
            false,
            "start-producer-stop",
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            canterlot_hub::delivery::control::StopExecutionOutcome::Requested { .. }
        ));
    }
    let end = marker(f, execution);
    release.send(()).unwrap();
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert!(reserve(f, &req).await.is_none());
    if !close {
        sqlx::query("update executions set state='stopped' where id=$1")
            .bind(execution)
            .execute(&f.pool)
            .await
            .unwrap();
        let mut tx = f.pool.begin().await.unwrap();
        let ordinary = canterlot_hub::executions::start_in_tx(
            &mut tx,
            f.scope().owner,
            conversation,
            Uuid::now_v7(),
        )
        .await;
        assert!(matches!(
            ordinary,
            Err(canterlot_hub::executions::ExecutionError::NamedBindingRequired)
        ));
        tx.rollback().await.unwrap();
    }
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn start_producer_discards_queued_start_after_stop() {
    stop_or_close_at_dequeue(testkit::db().await, false).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn start_producer_discards_queued_start_after_closure() {
    stop_or_close_at_dequeue(testkit::db().await, true).await;
}

#[tokio::test]
async fn start_producer_rolls_back_on_failed_commit() {
    let pool = testkit::db().await;
    let (mut g, receipt) = ready(pool, "opencode").await;
    let f = &mut g.f;
    let req = request(f, receipt.request_id, "opencode");
    sqlx::raw_sql(
        "create function test_fail_start_commit() returns trigger language plpgsql as
           $$ begin raise exception 'synthetic Start commit failure'; end $$;
         create constraint trigger test_fail_start_commit after insert on go_native_transfer_intents
           deferrable initially deferred for each row execute function test_fail_start_commit();",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let result = testkit::reserve_native_start(
        &f.pool,
        &f.hub.registry,
        ReleaseGates::tests_with_go_native_execution(),
        &req,
        &LimitsConfig::default(),
    )
    .await;
    assert!(
        result
            .err()
            .is_some_and(|error| error.to_string().contains("synthetic Start commit failure"))
    );
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
}

#[path = "start_producer/http.rs"]
mod http;

#[path = "start_producer/owner_compact.rs"]
mod owner_compact;
