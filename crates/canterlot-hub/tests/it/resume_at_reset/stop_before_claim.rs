use super::*;
use canterlot_hub::{
    delivery::{
        SubmittedInput,
        control::{StopExecutionOutcome, StopOutcome},
        dispatch::{BlockReason, DispatchOutcome, GateInputs, dispatch_next},
    },
    executions::{self, StartedExecution},
    model::ExecutionState,
    outbox::{self, Claim, CommandRow, HandOff},
};
use canterlot_proto::worker::v1::control_down;
use serde_json::json;

struct ArmedWake {
    id: Uuid,
    due: DateTime<Utc>,
}

#[derive(Debug, sqlx::FromRow)]
struct InputStatus {
    id: Uuid,
    command_id: Uuid,
    idempotency_key: String,
    origin: Option<Value>,
    owner_authored: bool,
    state: String,
    delivery_state: String,
    dispatch_attempt: i32,
    dispatch_claimed_at: Option<DateTime<Utc>>,
}

async fn input_status(f: &Fixture, id: Uuid) -> InputStatus {
    sqlx::query_as(
        "select i.id, i.command_id, i.idempotency_key, i.origin, i.owner_authored, i.state,
                c.delivery_state, c.dispatch_attempt, c.dispatch_claimed_at
           from inputs i join commands c on c.id=i.command_id
          where i.conversation_id=$1 and i.id=$2",
    )
    .bind(f.seed.conversation_id)
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn post(
    f: &Fixture,
    path: &str,
    key: &str,
    body: Option<Value>,
    status: u16,
) -> canterlot_hub::testkit::TestResponse {
    let response = f
        .client
        .send(Method::POST, &f.path(path), Some(key), body)
        .await;
    assert_eq!(
        response.status,
        status,
        "{path}: {}",
        String::from_utf8_lossy(&response.body)
    );
    response
}

async fn arm_wake(f: &Fixture, execution: Uuid) -> ArmedWake {
    let at = now();
    let reset = at + TimeDelta::hours(1);
    plain_stop(f, execution, "claude", Window::FiveHour, Some(reset), at).await;
    let response = post(f, "/auto-resume", "arm-stop-test", None, 200).await;
    assert_eq!(response.json::<Value>(), "armed");
    let id = f.seed.conversation_id;
    assert!(resume_pending(&f.pool, id).await);
    let job: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    observe(
        f,
        "claude",
        Window::FiveHour,
        20,
        Some(reset + TimeDelta::hours(5)),
        reset + TimeDelta::seconds(30),
    )
    .await;
    ArmedWake {
        id: job,
        due: reset + TimeDelta::seconds(120),
    }
}

async fn job_result(f: &Fixture, wake: &ArmedWake) -> (String, Value) {
    sqlx::query_as("select state, coalesce(result, 'null'::jsonb) from scheduled_jobs where id=$1")
        .bind(wake.id)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn fire_wake(f: &Fixture, wake: &ArmedWake) -> InputStatus {
    // Здесь и у HTTP нет фонового потребителя dispatch. Между commit таймера
    // и первой выдачей тест сам вызывает действие владельца.
    tick(&f.pool, wake.due).await;
    let (state, result) = job_result(f, wake).await;
    assert_eq!(state, "fired", "{result}");
    assert_eq!(result["skipped"], Value::Null, "{result}");
    assert!(!resume_pending(&f.pool, f.seed.conversation_id).await);
    let id: Uuid = serde_json::from_value(result["input_id"].clone()).unwrap();
    let input = input_status(f, id).await;
    assert_eq!(input.idempotency_key, format!("wake:{}", wake.id));
    assert_eq!(
        input.origin.as_ref().unwrap()["event"]["kind"],
        "limit_resumed"
    );
    assert!(!input.owner_authored);
    assert_eq!(input.state, "queued");
    assert_eq!(input.delivery_state, "held");
    assert_eq!(input.dispatch_attempt, 0);
    assert_eq!(input.dispatch_claimed_at, None);
    eprintln!("wake job={} committed: {input:?}", wake.id);
    input
}

async fn dispatch(f: &Fixture) -> DispatchOutcome {
    dispatch_next(
        &f.pool,
        f.seed.conversation_id,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap()
}

async fn claim(f: &Fixture, input: &InputStatus) -> Option<Claim> {
    let row: CommandRow = sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt from commands where id=$1",
    )
    .bind(input.command_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(row.payload["input_id"], json!(input.id));
    outbox::claim_for_send(&f.pool, &row).await.unwrap()
}

async fn assert_no_first_claim(f: &Fixture, wake: &ArmedWake, input: &InputStatus) {
    let claimed = claim(f, input).await;
    if let Some(claimed) = &claimed {
        assert!(claimed.newly_claimed);
        assert_eq!(claimed.row.id, input.command_id);
        assert_eq!(claimed.row.dispatch_attempt, 1);
    }
    let final_state = input_status(f, input.id).await;
    assert!(
        claimed.is_none() && final_state.dispatch_claimed_at.is_none(),
        "stopped wake reached first outbox claim: job={} final={final_state:?}",
        wake.id
    );
    assert_eq!(final_state.state, "cancelled");
    assert_eq!(final_state.delivery_state, "completed");
}

async fn stop(f: &Fixture) {
    let resp = post(f, "/stop", "owner-stop", Some(json!({"force": false})), 200).await;
    assert!(matches!(
        resp.json::<StopExecutionOutcome>(),
        StopExecutionOutcome::Requested { force: false, .. }
    ));
    assert!(
        pause_reasons(&f.pool, f.seed.conversation_id)
            .await
            .contains(&PauseReason::UserStop)
    );
}

async fn interrupt(f: &Fixture) -> Option<Uuid> {
    let resp = post(f, "/interrupt", "owner-interrupt", None, 200).await;
    let StopOutcome::Requested {
        interrupt_command_id,
        withdraw_command_id,
    } = resp.json();
    assert!(interrupt_command_id.is_some());
    withdraw_command_id
}

async fn set_execution(f: &Fixture, id: Uuid, state: ExecutionState, outcome: Option<&str>) {
    executions::set_state(&f.pool, id, state, outcome, Uuid::now_v7())
        .await
        .unwrap();
}

#[tokio::test]
async fn queued_wake_cannot_claim_after_interrupt() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;

    assert_eq!(interrupt(&f).await, None);
    eprintln!("after interrupt: {:?}", input_status(&f, input.id).await);
    eprintln!("after dispatch: {:?}", dispatch(&f).await);
    assert_no_first_claim(&f, &wake, &input).await;

    let owner: SubmittedInput = post(
        &f,
        "/inputs",
        "owner-after-cancelled-wake",
        Some(json!({"content":[{"type":"text","text":"Новый ввод после прерывания"}]})),
        201,
    )
    .await
    .json();
    assert_ne!(owner.command_id, input.command_id);
    let status = input_status(&f, owner.input_id).await;
    assert!(status.owner_authored);
    assert_dispatched(&f, &status).await;
    assert!(
        claim(&f, &status)
            .await
            .expect("fresh owner input")
            .newly_claimed
    );
}

#[tokio::test]
async fn queued_wake_cannot_claim_after_stop_and_resume_with_continue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;

    stop(&f).await;
    assert!(matches!(
        dispatch(&f).await,
        DispatchOutcome::Blocked(reasons)
            if reasons.iter().any(|r| matches!(r, BlockReason::Paused(p) if p.contains(&PauseReason::UserStop)))
    ));
    eprintln!("after stop: {:?}", input_status(&f, input.id).await);
    // Воспроизводим переходы воркера через обработчик состояния, не запуская процесс.
    set_execution(&f, execution, ExecutionState::Stopping, None).await;
    set_execution(&f, execution, ExecutionState::Stopped, Some("user_stop")).await;
    let resumed: StartedExecution = post(
        &f,
        "/resume",
        "owner-resume",
        Some(json!({"continue_queue": true})),
        201,
    )
    .await
    .json();
    assert_ne!(resumed.execution_id, execution);
    assert!(
        pause_reasons(&f.pool, f.seed.conversation_id)
            .await
            .is_empty()
    );
    set_execution(&f, resumed.execution_id, ExecutionState::Starting, None).await;
    set_execution(&f, resumed.execution_id, ExecutionState::Running, None).await;

    eprintln!("after resume and dispatch: {:?}", dispatch(&f).await);
    assert_no_first_claim(&f, &wake, &input).await;
}

#[tokio::test]
async fn dispatched_wake_cannot_claim_after_interrupt() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;

    assert_dispatched(&f, &input).await;
    if let Some(withdraw) = interrupt(&f).await {
        let target: (Uuid, i32) = sqlx::query_as(
            "select target_command_id, (payload->>'target_dispatch_attempt')::int
               from commands where id=$1 and kind='withdraw_input'",
        )
        .bind(withdraw)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(target, (input.command_id, 1));
    } else {
        assert_eq!(input_status(&f, input.id).await.state, "cancelled");
    }
    eprintln!(
        "after targeted withdraw: {:?}",
        input_status(&f, input.id).await
    );
    assert_no_first_claim(&f, &wake, &input).await;
}

async fn assert_dispatched(f: &Fixture, input: &InputStatus) {
    assert!(matches!(
        dispatch(f).await,
        DispatchOutcome::Dispatched { input_id, command_id, attempt: 1, .. }
            if input_id == input.id && command_id == input.command_id
    ));
    let state = input_status(f, input.id).await;
    assert_eq!(state.state, "dispatched");
    assert_eq!(state.delivery_state, "pending");
    assert_eq!(state.dispatch_attempt, 1);
    assert_eq!(state.dispatch_claimed_at, None);
    eprintln!("before first claim: {state:?}");
}

#[tokio::test]
async fn stop_before_wake_prevents_creating_an_input() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;

    stop(&f).await;
    assert!(!resume_pending(&f.pool, f.seed.conversation_id).await);
    tick(&f.pool, wake.due).await;
    let (state, result) = job_result(&f, &wake).await;
    assert_ne!(state, "pending", "{result}");
    assert!(result["input_id"].is_null(), "{result}");
    assert!(wake_texts(&f.pool, f.seed.conversation_id).await.is_empty());
    eprintln!(
        "stop before wake job={}: state={state} result={result}",
        wake.id
    );
}

#[tokio::test]
async fn owner_cannot_submit_wake_key_and_normal_input_can_claim_after_interrupt() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    live(&f).await;
    let body = json!({"content":[{"type":"text","text":"Новый ввод владельца"}]});
    let rejected = post(
        &f,
        "/inputs",
        "wake:00000000-0000-0000-0000-000000000000",
        Some(body.clone()),
        400,
    )
    .await;
    assert_eq!(rejected.json::<Value>()["error"]["code"], "invalid_request");

    let key = "independent-owner-input";
    let submitted: SubmittedInput = post(&f, "/inputs", key, Some(body), 201).await.json();
    let input = input_status(&f, submitted.input_id).await;
    assert_eq!(input.idempotency_key, key);
    assert_eq!(input.origin, None);
    assert!(input.owner_authored);
    assert_eq!(interrupt(&f).await, None);
    assert_dispatched(&f, &input).await;
    let claim = claim(&f, &input)
        .await
        .expect("owner input remains eligible");
    assert!(claim.newly_claimed);
    assert_eq!(claim.row.id, submitted.command_id);
    assert_eq!(claim.row.dispatch_attempt, 1);
    eprintln!(
        "owner input claimed: {:?}",
        input_status(&f, input.id).await
    );
}

#[tokio::test]
async fn wake_already_handed_to_transport_keeps_its_claim_after_interrupt() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;
    assert_dispatched(&f, &input).await;

    let claim = claim(&f, &input)
        .await
        .expect("wake without a stop can claim");
    assert!(claim.newly_claimed);
    let command = outbox::to_proto(&claim.row).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    assert_eq!(
        outbox::hand_off(&f.pool, &claim.row, command, &tx, claim.newly_claimed).await,
        HandOff::Sent
    );
    let Some(control_down::Msg::Command(sent)) = rx.try_recv().unwrap().msg else {
        panic!("expected command at transport boundary");
    };
    assert_eq!(sent.command_id, input.command_id.to_string());
    assert_eq!(sent.dispatch_attempt, 1);
    let before = input_status(&f, input.id).await;
    assert!(before.dispatch_claimed_at.is_some());

    assert!(interrupt(&f).await.is_some());
    let after = input_status(&f, input.id).await;
    assert_eq!(after.dispatch_claimed_at, before.dispatch_claimed_at);
    assert_eq!(after.dispatch_attempt, before.dispatch_attempt);
    eprintln!("already handed off before interrupt: {after:?}");
}

#[tokio::test]
async fn released_fresh_wake_cannot_claim_again_after_interrupt() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;
    assert_dispatched(&f, &input).await;

    let first = claim(&f, &input).await.expect("fresh claim before control");
    assert!(first.newly_claimed);
    let command = outbox::to_proto(&first.row).unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(rx);
    assert_eq!(
        outbox::hand_off(&f.pool, &first.row, command, &tx, first.newly_claimed).await,
        HandOff::Closed
    );
    let (claimed_at, prefix): (Option<DateTime<Utc>>, i32) = sqlx::query_as(
        "select dispatch_claimed_at, proven_unsent_through from commands where id=$1",
    )
    .bind(input.command_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!((claimed_at, prefix), (None, 1));
    interrupt(&f).await;
    assert_no_first_claim(&f, &wake, &input).await;
}

#[tokio::test]
async fn editing_queued_wake_does_not_make_it_an_owner_input() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;
    let response = f
        .client
        .send(
            Method::PATCH,
            &f.path(&format!("/inputs/{}", input.id)),
            Some("edit-wake"),
            Some(json!({"text":"Уточнённый текст","expected_revision":1})),
        )
        .await;
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let edited = input_status(&f, input.id).await;
    assert_eq!(edited.origin, input.origin);
    assert!(!edited.owner_authored);
    assert_eq!(edited.command_id, input.command_id);

    interrupt(&f).await;
    eprintln!(
        "after edited wake interrupt: {:?}",
        input_status(&f, input.id).await
    );
    eprintln!("after dispatch: {:?}", dispatch(&f).await);
    assert_no_first_claim(&f, &wake, &input).await;
}

async fn interrupt_while_wake_is_steered(pool: PgPool, claimed: bool) {
    use canterlot_hub::{
        delivery::{
            control::{SendNowOutcome, request_send_now},
            receipts::{InputReceipt, apply_input_receipt},
        },
        model::RunSlot,
        session::CAPABILITY_SEND_NOW_V1,
    };

    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let running = f.input("running-before-wake").await;
    let status = input_status(&f, running.input_id).await;
    assert_dispatched(&f, &status).await;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&f.pool, running.command_id, 1, receipt, Uuid::now_v7())
            .await
            .unwrap();
    }
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;
    // Тестовый харнесс не объявляет Send Now. Проверяем его обычный путь
    // на поддерживаемом харнессе без запуска процесса.
    sqlx::query("update conversations set harness='codex' where id=$1")
        .bind(f.seed.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let SendNowOutcome::Requested { steer_command_id } = request_send_now(
        &f.pool,
        f.seed.owner_id,
        f.seed.conversation_id,
        input.id,
        "steer-queued-wake",
        Uuid::now_v7(),
        &[CAPABILITY_SEND_NOW_V1.to_owned()],
    )
    .await
    .unwrap() else {
        panic!("expected a new steer");
    };
    let row: CommandRow = sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                    kind, payload, dispatch_attempt from commands where id=$1",
    )
    .bind(steer_command_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let before = if claimed {
        let claim = outbox::claim_for_send(&f.pool, &row)
            .await
            .unwrap()
            .expect("steer claim");
        assert!(claim.newly_claimed);
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(steer_command_id)
            .fetch_one(&f.pool)
            .await
            .unwrap()
    } else {
        None
    };
    assert_eq!(interrupt(&f).await, None);
    let after: (String, Option<DateTime<Utc>>) =
        sqlx::query_as("select delivery_state, dispatch_claimed_at from commands where id=$1")
            .bind(steer_command_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let current = input_status(&f, input.id).await;
    if claimed {
        assert!(before.is_some());
        assert_eq!(after, ("pending".into(), before));
        assert_eq!(current.state, "queued");
        assert_eq!(current.delivery_state, "held");
    } else {
        assert_eq!(after, ("completed".into(), None));
        assert_eq!(current.state, "cancelled");
        assert_eq!(current.delivery_state, "completed");
        assert!(
            outbox::claim_for_send(&f.pool, &row)
                .await
                .unwrap()
                .is_none()
        );
    }
    let (slot, slot_input, attempt): (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
            "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
        )
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        RunSlot::from_columns(&slot, slot_input, attempt).unwrap(),
        RunSlot::Running {
            input_id: running.input_id
        }
    );
    eprintln!(
        "wake={} steer={} claim={claimed} delivery={after:?} input={current:?}",
        wake.id, steer_command_id
    );
}

#[tokio::test]
async fn interrupt_settles_unissued_wake_steer() {
    let pool = canterlot_hub::testkit::db().await;
    interrupt_while_wake_is_steered(pool, false).await;
}

#[tokio::test]
async fn interrupt_preserves_claimed_wake_steer() {
    let pool = canterlot_hub::testkit::db().await;
    interrupt_while_wake_is_steered(pool, true).await;
}

#[path = "claimed_wake.rs"]
mod claimed_wake;
