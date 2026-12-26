//! Ручное вливание действительно зарезервированного именованного ввода в идущий
//! ход: резерв снимается в той же транзакции ровно один раз, повтор квитанции
//! ничего не добавляет, а отказ и неясный исход не освобождают резерв и не
//! допускают молчаливого повтора.

use axum::http::Method;
use canterlot_hub::{
    delivery::{
        dispatch::{DispatchOutcome, GateInputs, dispatch_next_with_named_context},
        receipts::{
            ApplyOutcome, Ignored, InputReceipt, apply_input_receipt, apply_input_receipt_in_tx,
        },
    },
    go_usage,
    model::{InputState, RunSlot},
    quota_identity::QuotaPair,
    quota_lifecycle::GO_SUBSCRIPTION,
    quota_turns::{self, TurnWorkload},
};
use canterlot_proto::worker::v1::{RunEnd, RunFinished, record_body::Body};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::support::go_named_fixture::{ACC_A, Fixture};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec![
            "pilot_v1".into(),
            "instructions_v1".into(),
            "go_execution_v1".into(),
            "send_now_v1".into(),
        ],
    }
}

struct Reserved {
    conversation: Uuid,
    execution: Uuid,
    first_input: Uuid,
    first_command: Uuid,
    second_input: Uuid,
    second_command: Uuid,
}

async fn reserved_second_input(
    f: &Fixture,
    prefix: &str,
) -> Result<Reserved, Box<dyn std::error::Error + Send + Sync>> {
    let (conversation, execution) = f.create_named_chat(&format!("{prefix}-create")).await?;
    f.confirm_start(execution).await?;
    let (first_input, first_command) = f
        .submit_owner_input(conversation, &format!("{prefix}-first"), "первый")
        .await?;
    let dispatched = dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate(),
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            DispatchOutcome::Dispatched {
                input_id,
                command_id,
                execution_id,
                ..
            } if input_id == first_input && command_id == first_command && execution_id == execution
        ),
        "{dispatched:?}"
    );
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&f.pool, first_command, 1, receipt, Uuid::now_v7()).await?;
    }
    let (second_input, second_command) = f
        .submit_owner_input(conversation, &format!("{prefix}-second"), "второй")
        .await?;
    assert_eq!(
        assignment(f, second_command).await?,
        ("assigned".into(), None),
        "queued named input holds its own reservation"
    );
    assert_eq!(
        slot(f, conversation).await?,
        RunSlot::Running {
            input_id: first_input
        }
    );
    Ok(Reserved {
        conversation,
        execution,
        first_input,
        first_command,
        second_input,
        second_command,
    })
}

async fn assignment(
    f: &Fixture,
    command: Uuid,
) -> Result<(String, Option<i64>), Box<dyn std::error::Error + Send + Sync>> {
    Ok(
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(command)
            .fetch_one(&f.pool)
            .await?,
    )
}

async fn assignment_details(
    f: &Fixture,
    command: Uuid,
) -> Result<(String, Option<i64>, bool, bool), Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_as(
        "select state, completion_seq, transmission_started_at is not null,
                cancelled_at is not null
           from quota_turn_assignments where turn_id=$1",
    )
    .bind(command)
    .fetch_one(&f.pool)
    .await?)
}

async fn slot(
    f: &Fixture,
    conversation: Uuid,
) -> Result<RunSlot, Box<dyn std::error::Error + Send + Sync>> {
    let (name, id, attempt): (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot, run_slot_input_id, run_slot_attempt
           from queue_state where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    Ok(RunSlot::from_columns(&name, id, attempt)?)
}

async fn input_state(
    f: &Fixture,
    input: Uuid,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input)
        .fetch_one(&f.pool)
        .await?)
}

async fn command_delivery(
    f: &Fixture,
    command: Uuid,
) -> Result<(String, Option<String>, i32, Option<Value>), Box<dyn std::error::Error + Send + Sync>>
{
    Ok(sqlx::query_as(
        "select delivery_state, last_status, dispatch_attempt, result
           from commands where id=$1",
    )
    .bind(command)
    .fetch_one(&f.pool)
    .await?)
}

async fn workload(f: &Fixture) -> Result<TurnWorkload, Box<dyn std::error::Error + Send + Sync>> {
    let mut conn = f.pool.acquire().await?;
    Ok(quota_turns::turn_workload_in_tx(
        &mut conn,
        f.owner,
        &QuotaPair::new(GO_SUBSCRIPTION, ACC_A)?,
    )
    .await?)
}

async fn send_now(
    f: &Fixture,
    conversation: Uuid,
    input: Uuid,
    key: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let response = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs/{input}/send-now"),
            Some(key),
            None,
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    Ok(body["requested"]["steer_command_id"]
        .as_str()
        .ok_or("steer command id")?
        .parse()?)
}

async fn finish_first_turn(
    f: &Fixture,
    turn: &Reserved,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    f.ingest_sj(
        Uuid::now_v7(),
        0,
        vec![Body::RunFinished(RunFinished {
            execution_id: turn.execution.to_string(),
            input_command_id: turn.first_command.to_string(),
            duration_ms: 1000,
            machine_time_ms: 1000,
            end: RunEnd::Completed as i32,
            ..Default::default()
        })],
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn successful_manual_steer_releases_reserved_turn_once() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "steer-ok").await?;
    assert_eq!(workload(&f).await?.active_paid, 2);
    let steer = send_now(&f, turn.conversation, turn.second_input, "steer-ok-key").await?;
    let steer_binding: (String, String, String) = sqlx::query_as(
        "select c.kind, b.kind, b.account
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(steer)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (
            steer_binding.0.as_str(),
            steer_binding.1.as_str(),
            steer_binding.2.as_str()
        ),
        ("go_steer", "go_steer", ACC_A)
    );
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None)
    );
    assert!(matches!(
        apply_input_receipt(
            &f.pool,
            steer,
            1,
            InputReceipt::TransmissionStarted,
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::Transmitting
        }
    ));
    assert_eq!(input_state(&f, turn.second_input).await?, "transmitting");
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None),
        "transmission alone does not settle the held reservation"
    );

    // Резерв снимается в той же транзакции, что и принятие вливания: откат
    // возвращает и ввод, и команду, и назначение.
    let correlation = Uuid::now_v7();
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    let outcome =
        apply_input_receipt_in_tx(&mut tx, steer, 1, InputReceipt::Accepted, correlation).await?;
    assert!(matches!(
        outcome,
        ApplyOutcome::Applied {
            input_state: InputState::Accepted
        }
    ));
    let inside: (String, String) = sqlx::query_as(
        "select (select state from inputs where id=$1),
                (select state from quota_turn_assignments where turn_id=$2)",
    )
    .bind(turn.second_input)
    .bind(turn.second_command)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(inside, ("accepted".into(), "cancelled".into()));
    tx.rollback().await?;
    assert_eq!(input_state(&f, turn.second_input).await?, "transmitting");
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None)
    );
    let (delivery, last_status, _, result) = command_delivery(&f, turn.second_command).await?;
    assert_eq!(
        (delivery.as_str(), last_status, result),
        ("held", None, None)
    );

    assert!(matches!(
        apply_input_receipt(&f.pool, steer, 1, InputReceipt::Accepted, Uuid::now_v7(),).await?,
        ApplyOutcome::Applied {
            input_state: InputState::Accepted
        }
    ));
    assert_eq!(input_state(&f, turn.second_input).await?, "accepted");
    assert_eq!(
        slot(&f, turn.conversation).await?,
        RunSlot::Running {
            input_id: turn.first_input
        }
    );
    assert_eq!(
        assignment_details(&f, turn.second_command).await?,
        ("cancelled".into(), None, false, true),
        "the merged input releases its held reservation without a completion"
    );
    assert_eq!(
        command_delivery(&f, turn.second_command).await?,
        (
            "completed".into(),
            Some("accepted".into()),
            0,
            Some(json!({"superseded": "accepted"}))
        )
    );
    assert_eq!(workload(&f).await?.active_paid, 1);

    // Повтор успешной квитанции ничего не меняет и не пишет новое событие.
    let event_count: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_state_changed'",
    )
    .bind(turn.conversation)
    .fetch_one(&f.pool)
    .await?;
    let duplicate =
        apply_input_receipt(&f.pool, steer, 1, InputReceipt::Accepted, Uuid::now_v7()).await?;
    assert!(matches!(
        duplicate,
        ApplyOutcome::Ignored(Ignored::Terminal) | ApplyOutcome::Ignored(Ignored::NotMonotonic)
    ));
    assert_eq!(
        assignment_details(&f, turn.second_command).await?,
        ("cancelled".into(), None, false, true)
    );
    assert_eq!(input_state(&f, turn.second_input).await?, "accepted");
    let events_after: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_state_changed'",
    )
    .bind(turn.conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(events_after, event_count);

    finish_first_turn(&f, &turn).await?;
    assert_eq!(
        assignment(&f, turn.first_command).await?,
        ("completed".into(), Some(1))
    );
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("cancelled".into(), None)
    );
    let after_finish = workload(&f).await?;
    assert_eq!(after_finish.active_paid, 0);
    assert_eq!(after_finish.awaiting_reflection_paid, 1);
    f.publish_snapshot().await?;
    let covered: TurnWorkload = workload(&f).await?;
    assert_eq!(
        covered,
        TurnWorkload::default(),
        "no phantom workload remains after the covering poll"
    );
    let completion_seq: i64 = sqlx::query_scalar(
        "select completion_seq from go_usage_poll_state where owner_id=$1 and account=$2",
    )
    .bind(f.owner)
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(completion_seq, 1, "the merged input is not a second turn");
    Ok(())
}

#[tokio::test]
async fn unsuccessful_and_duplicate_steer_keeps_reservation_for_next_turn() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "steer-reject").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "steer-reject-key").await?;
    let outcome = apply_input_receipt(
        &f.pool,
        steer,
        1,
        InputReceipt::ExplicitRejection {
            reason: "input_too_long".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        outcome,
        ApplyOutcome::Applied {
            input_state: InputState::Queued
        }
    ));
    assert_eq!(input_state(&f, turn.second_input).await?, "queued");
    assert_eq!(
        slot(&f, turn.conversation).await?,
        RunSlot::Running {
            input_id: turn.first_input
        }
    );
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None),
        "failed steer keeps the queued input reservation"
    );
    assert_eq!(
        command_delivery(&f, turn.second_command).await?,
        ("held".into(), None, 0, None)
    );
    assert_eq!(workload(&f).await?.active_paid, 2);
    let command_count: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&f.pool)
            .await?;
    let event_count: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_state_changed'",
    )
    .bind(turn.conversation)
    .fetch_one(&f.pool)
    .await?;
    let duplicate = apply_input_receipt(
        &f.pool,
        steer,
        1,
        InputReceipt::ExplicitRejection {
            reason: "input_too_long".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        duplicate,
        ApplyOutcome::Ignored(Ignored::Terminal) | ApplyOutcome::Ignored(Ignored::NotMonotonic)
    ));
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from commands where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&f.pool)
            .await?,
        command_count
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from events where conversation_id=$1 and kind='input_state_changed'",
        )
        .bind(turn.conversation)
        .fetch_one(&f.pool)
        .await?,
        event_count
    );
    assert_eq!(input_state(&f, turn.second_input).await?, "queued");
    assert_eq!(
        command_delivery(&f, turn.second_command).await?,
        ("held".into(), None, 0, None)
    );
    Ok(())
}

#[tokio::test]
async fn ambiguous_and_late_accepted_steer_keeps_reservation_until_proof() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "steer-ambiguous").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "steer-amb-key").await?;
    assert!(matches!(
        apply_input_receipt(
            &f.pool,
            steer,
            1,
            InputReceipt::TransmissionStarted,
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::Transmitting
        }
    ));
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None)
    );
    assert!(matches!(
        apply_input_receipt(
            &f.pool,
            steer,
            1,
            InputReceipt::AcceptanceUndetermined,
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::AcceptanceUnconfirmed
        }
    ));
    assert_eq!(
        input_state(&f, turn.second_input).await?,
        "acceptance_unconfirmed"
    );
    let pauses: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&f.pool)
            .await?;
    assert!(
        pauses
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|reason| {
                reason["reason"] == "unconfirmed_delivery"
                    && reason["input_id"] == json!(turn.second_input)
            })),
        "ambiguous steer must be visible to the owner: {pauses}"
    );
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None),
        "ambiguous steer does not release the reservation"
    );
    assert_eq!(
        command_delivery(&f, turn.second_command).await?,
        ("held".into(), None, 0, None)
    );
    assert_eq!(
        slot(&f, turn.conversation).await?,
        RunSlot::Running {
            input_id: turn.first_input
        }
    );
    assert!(
        !matches!(
            dispatch_next_with_named_context(
                &f.pool,
                turn.conversation,
                gate(),
                Some(f.named_context()),
                Uuid::now_v7(),
            )
            .await?,
            DispatchOutcome::Dispatched { .. }
        ),
        "an ambiguous steer must not be retransmitted"
    );
    assert_eq!(
        input_state(&f, turn.second_input).await?,
        "acceptance_unconfirmed"
    );
    assert_eq!(
        command_delivery(&f, turn.second_command).await?,
        ("held".into(), None, 0, None)
    );
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None)
    );
    let duplicate = apply_input_receipt(
        &f.pool,
        steer,
        1,
        InputReceipt::AcceptanceUndetermined,
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        duplicate,
        ApplyOutcome::Ignored(Ignored::Terminal) | ApplyOutcome::Ignored(Ignored::NotMonotonic)
    ));
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None)
    );

    // Позднее доказательство принятия освобождает резерв ровно один раз.
    assert!(matches!(
        apply_input_receipt(&f.pool, steer, 1, InputReceipt::Accepted, Uuid::now_v7(),).await?,
        ApplyOutcome::Applied {
            input_state: InputState::Accepted
        }
    ));
    assert_eq!(input_state(&f, turn.second_input).await?, "accepted");
    assert_eq!(
        assignment_details(&f, turn.second_command).await?,
        ("cancelled".into(), None, false, true)
    );
    assert_eq!(
        command_delivery(&f, turn.second_command).await?,
        (
            "completed".into(),
            Some("accepted".into()),
            0,
            Some(json!({"superseded": "accepted"}))
        )
    );
    let pauses: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(pauses, json!([]));
    assert_eq!(workload(&f).await?.active_paid, 1);
    assert!(matches!(
        apply_input_receipt(&f.pool, steer, 1, InputReceipt::Accepted, Uuid::now_v7(),).await?,
        ApplyOutcome::Ignored(Ignored::Terminal) | ApplyOutcome::Ignored(Ignored::NotMonotonic)
    ));
    assert_eq!(
        assignment_details(&f, turn.second_command).await?,
        ("cancelled".into(), None, false, true)
    );
    assert_eq!(workload(&f).await?.active_paid, 1);
    Ok(())
}

async fn expire_purge_steer(f: &Fixture, steer: Uuid) -> TestResult {
    // Срок команды уже истёк к проходу диспетчера. Квитанцию пишет сама уборка.
    sqlx::query("update commands set created_at='2000-01-01 UTC' where id=$1")
        .bind(steer)
        .execute(&f.pool)
        .await?;
    assert_eq!(
        canterlot_hub::delivery::receipts::expire_steers(
            &f.pool,
            canterlot_hub::config::HubTimers::default().steer_outcome,
        )
        .await?,
        1
    );
    Ok(())
}

async fn purge_command_row(
    f: &Fixture,
    command: Uuid,
) -> Result<canterlot_hub::outbox::CommandRow, sqlx::Error> {
    sqlx::query_as(
        "select id,machine_id,conversation_id,execution_id,execution_generation,
                kind,payload,dispatch_attempt from commands where id=$1",
    )
    .bind(command)
    .fetch_one(&f.pool)
    .await
}

async fn claim_purge_command(f: &Fixture, command: Uuid) -> TestResult {
    let row = purge_command_row(f, command).await?;
    claim_named_test_command(f, &row).await?;
    Ok(())
}

async fn claim_named_test_command(
    f: &Fixture,
    row: &canterlot_hub::outbox::CommandRow,
) -> Result<canterlot_hub::outbox::Claim, Box<dyn std::error::Error + Send + Sync>> {
    Ok(canterlot_hub::outbox::claim_for_send_for_named_context(
        &f.pool,
        row,
        &gate().session_capabilities,
        f.named_context(),
    )
    .await?
    .expect("named outbox claim"))
}

async fn hand_off_purge_steer(
    f: &Fixture,
    steer: Uuid,
    sender: &tokio::sync::mpsc::Sender<canterlot_proto::worker::v1::ControlDown>,
) -> Result<canterlot_hub::outbox::HandOff, Box<dyn std::error::Error + Send + Sync>> {
    use canterlot_hub::{config::HubTimers, outbox, session::Registry, testkit};

    let row = purge_command_row(f, steer).await?;
    let claim = claim_named_test_command(f, &row).await?;
    assert!(claim.newly_claimed);
    let registry = Registry::new(HubTimers::default());
    let _worker = testkit::fake_session(
        &registry,
        f.machine,
        &["pilot_v1", "go_execution_v1", "send_now_v1"],
        true,
    );
    let command = outbox::to_proto_for_session(&claim.row, &registry)?;
    Ok(outbox::hand_off(&f.pool, &claim.row, command, sender, claim.newly_claimed).await)
}

async fn dispatch_purge_second_input(f: &Fixture, turn: &Reserved) -> TestResult {
    let dispatched = dispatch_next_with_named_context(
        &f.pool,
        turn.conversation,
        gate(),
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            DispatchOutcome::Dispatched { command_id, attempt: 1, .. }
                if command_id == turn.second_command
        ),
        "{dispatched:?}"
    );
    assert_eq!(
        slot(f, turn.conversation).await?,
        RunSlot::Dispatching {
            input_id: turn.second_input,
            attempt: 1
        }
    );
    Ok(())
}

async fn finish_and_cover_purge_first_input(f: &Fixture, turn: &Reserved) -> TestResult {
    finish_first_turn(f, turn).await?;
    assert_eq!(
        assignment(f, turn.first_command).await?,
        ("completed".into(), Some(1))
    );
    assert_eq!(workload(f).await?.awaiting_reflection_paid, 1);
    f.publish_snapshot().await?;
    let covered = workload(f).await?;
    assert_eq!(
        (covered.active_paid, covered.awaiting_reflection_paid),
        (1, 0)
    );
    Ok(())
}

#[tokio::test]
async fn only_current_named_poll_retires_first_paid_completion() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "coverage-provenance").await?;
    finish_first_turn(&f, &turn).await?;
    assert_eq!(
        assignment(&f, turn.first_command).await?,
        ("completed".into(), Some(1))
    );
    let activation: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "select activation_established_at from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(f.owner)
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    f.publish_snapshot_started_at(activation - chrono::Duration::microseconds(1))
        .await?;

    let mut tx = f.pool.begin().await?;
    go_usage::lock_poll_pair_in_tx(&mut tx, f.owner, ACC_A).await?;
    let early = go_usage::load_latest_snapshot_in_tx(&mut tx, f.owner, ACC_A)
        .await?
        .expect("published preactivation poll");
    assert_eq!(early.attempt, 2);
    assert_eq!(early.completion_boundary, 1);
    assert!(early.hub_started_at < activation);
    assert!(
        !go_usage::has_current_named_provenance_in_tx(&mut tx, f.owner, ACC_A, early.attempt)
            .await?
    );
    let matches_paid_source: bool = sqlx::query_scalar(
        "select exists (
           select 1 from quota_turn_assignments a
           join go_command_bindings b on b.command_id=a.turn_id
           join go_completed_paid_workload w on w.owner_id=a.owner_id and w.account=a.account
           join go_usage_snapshots s on (s.owner_id,s.provider,s.account)=(w.owner_id,w.provider,w.account)
           join quota_pair_lifecycle l on (l.owner_id,l.provider,l.account)=(s.owner_id,s.provider,s.account)
           where a.turn_id=$1 and b.kind='go_input' and b.pricing='paid'
             and a.billing='paid' and a.completion_seq=w.earliest_seq
             and w.outstanding_paid=1 and not w.synthetic and w.post_attempt is null
             and (w.confirmed_source_pin_id,w.through_pin_id)
                 is not distinct from (a.confirmed_source_pin_id,a.through_pin_id)
             and a.completion_machine_id=b.machine_id and b.machine_id=w.source_machine_id
             and w.source_machine_id=s.source_machine_id
             and a.completion_profile_id=b.profile_id and b.profile_id=w.source_profile_id
             and w.source_profile_id=s.profile_id
             and a.completion_binding_revision=b.binding_revision and b.binding_revision=s.binding_revision
             and a.completion_account_revision=b.account_revision and b.account_revision=s.source_revision
             and a.completion_activation_epoch=w.activation_epoch and w.activation_epoch=s.activation_epoch
             and s.activation_epoch=l.activation_epoch and s.confirmation_id=l.confirmation_id
             and s.attempt>l.activation_attempt_floor
             and a.completion_restore_generation=w.restore_generation and w.restore_generation=s.restore_generation
             and s.restore_generation=$2 and s.connection_id=$3
         )",
    )
    .bind(turn.first_command)
    .bind(f.restore)
    .bind(f.connection)
    .fetch_one(&mut *tx)
    .await?;
    assert!(
        matches_paid_source,
        "the completion and poll share real source evidence"
    );
    tx.commit().await?;
    let pending = workload(&f).await?;
    assert_eq!(
        (pending.active_paid, pending.awaiting_reflection_paid),
        (1, 1)
    );

    f.publish_snapshot().await?;
    let mut tx = f.pool.begin().await?;
    go_usage::lock_poll_pair_in_tx(&mut tx, f.owner, ACC_A).await?;
    let current = go_usage::load_latest_snapshot_in_tx(&mut tx, f.owner, ACC_A)
        .await?
        .expect("published current poll");
    assert_eq!(current.attempt, early.attempt + 1);
    assert_eq!(current.completion_boundary, early.completion_boundary);
    assert!(current.hub_started_at >= activation);
    assert!(current.hub_started_at >= early.hub_received_at);
    assert!(
        go_usage::has_current_named_provenance_in_tx(&mut tx, f.owner, ACC_A, current.attempt)
            .await?
    );
    tx.commit().await?;
    let covered = workload(&f).await?;
    assert_eq!(
        (covered.active_paid, covered.awaiting_reflection_paid),
        (1, 0)
    );
    assert_eq!(
        assignment(&f, turn.second_command).await?,
        ("assigned".into(), None)
    );
    Ok(())
}

async fn stop_steer_test_execution(f: &Fixture, execution: Uuid) -> TestResult {
    use canterlot_hub::model::ExecutionState;

    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Stopped, Some("user_stop")),
    ] {
        canterlot_hub::executions::set_state(&f.pool, execution, state, outcome, Uuid::now_v7())
            .await?;
    }
    Ok(())
}

async fn withdraw_purge_second_input(f: &Fixture, turn: &Reserved) -> TestResult {
    claim_purge_command(f, turn.second_command).await?;
    apply_input_receipt(
        &f.pool,
        turn.second_command,
        1,
        InputReceipt::Stored,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        apply_input_receipt(
            &f.pool,
            turn.second_command,
            1,
            InputReceipt::Withdrawn,
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::Queued
        }
    );
    Ok(())
}

async fn purge_steer_test_chat(f: &Fixture, turn: &Reserved, expected_paid: u64) -> TestResult {
    assert_eq!(
        assignment(f, turn.second_command).await?,
        ("assigned".into(), None)
    );
    stop_steer_test_execution(f, turn.execution).await?;
    let path = format!("/api/v1/conversations/{}", turn.conversation);
    for (path, key) in [
        (path.clone(), "steer-test-trash"),
        (format!("{path}/trash"), "steer-test-purge"),
    ] {
        let response = f.client.send(Method::DELETE, &path, Some(key), None).await;
        assert_eq!(
            response.status.as_u16(),
            204,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
    }
    let original: bool = sqlx::query_scalar(
        "select exists(select 1 from commands where conversation_id=$1
           and kind in ('go_steer','go_input'))",
    )
    .bind(turn.conversation)
    .fetch_one(&f.pool)
    .await?;
    assert!(
        !original,
        "permanent purge must remove the input and steer commands"
    );
    let (completed, covered): (i64, i64) = sqlx::query_as(
        "select completion_seq,covered_completion_seq
           from go_usage_poll_state where owner_id=$1 and account=$2",
    )
    .bind(f.owner)
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (completed, covered),
        (1, 1),
        "only the first input was completed"
    );
    let after = workload(f).await?;
    assert_eq!(after.awaiting_reflection_paid, 0);
    assert_eq!(
        (after.active_paid, after.uncertain_paid),
        (expected_paid, expected_paid)
    );
    Ok(())
}

async fn purge_after_unclaimed_steer(withdraw: bool) -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "expired-unclaimed").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "expire-unclaimed").await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    assert_eq!(
        command_delivery(&f, steer).await?,
        (
            "completed".into(),
            Some("dispatch_deferred".into()),
            1,
            Some(json!({"reason":"steer_expired"}))
        )
    );
    assert_eq!(input_state(&f, turn.second_input).await?, "queued");
    dispatch_purge_second_input(&f, &turn).await?;
    if withdraw {
        withdraw_purge_second_input(&f, &turn).await?;
    }
    purge_steer_test_chat(&f, &turn, 0).await
}

#[tokio::test]
async fn expired_unclaimed_steer_allows_purge_of_unclaimed_ordinary_input() -> TestResult {
    purge_after_unclaimed_steer(false).await
}

#[tokio::test]
async fn expired_unclaimed_steer_allows_purge_of_withdrawn_ordinary_input() -> TestResult {
    purge_after_unclaimed_steer(true).await
}

#[tokio::test]
async fn expired_claimed_steer_keeps_possible_paid_work_after_purge() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "expired-claimed").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "expire-claimed").await?;
    claim_purge_command(&f, steer).await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    assert_eq!(
        input_state(&f, turn.second_input).await?,
        "acceptance_unconfirmed"
    );
    assert_eq!(command_delivery(&f, turn.second_command).await?.2, 0);
    purge_steer_test_chat(&f, &turn, 1).await
}

#[tokio::test]
async fn one_possibly_issued_steer_among_completed_steers_keeps_paid_work_after_purge() -> TestResult
{
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "multiple-steers").await?;
    let unclaimed = send_now(&f, turn.conversation, turn.second_input, "expire-first").await?;
    expire_purge_steer(&f, unclaimed).await?;
    let claimed = send_now(&f, turn.conversation, turn.second_input, "claim-second").await?;
    assert_ne!(unclaimed, claimed);
    claim_purge_command(&f, claimed).await?;
    for receipt in [
        InputReceipt::TransmissionStarted,
        InputReceipt::ExplicitRejection {
            reason: "adapter_rejected".into(),
        },
    ] {
        apply_input_receipt(&f.pool, claimed, 1, receipt, Uuid::now_v7()).await?;
    }
    assert_eq!(input_state(&f, turn.second_input).await?, "queued");
    finish_and_cover_purge_first_input(&f, &turn).await?;
    dispatch_purge_second_input(&f, &turn).await?;
    purge_steer_test_chat(&f, &turn, 1).await
}

async fn release_steer_through_full_channel(f: &Fixture, steer: Uuid) -> TestResult {
    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    sender.try_send(Default::default())?;
    assert_eq!(
        hand_off_purge_steer(f, steer, &sender).await?,
        canterlot_hub::outbox::HandOff::Full,
    );
    assert_steer_claim(f, steer, false, 1).await
}

async fn assert_steer_claim(f: &Fixture, steer: Uuid, claimed: bool, prefix: i32) -> TestResult {
    let observed: (bool, i32) = sqlx::query_as(
        "select dispatch_claimed_at is not null,proven_unsent_through from commands where id=$1",
    )
    .bind(steer)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(observed, (claimed, prefix));
    Ok(())
}

#[tokio::test]
async fn expired_steer_released_by_full_channel_allows_unclaimed_ordinary_purge() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "released-full").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "release-full").await?;
    release_steer_through_full_channel(&f, steer).await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    dispatch_purge_second_input(&f, &turn).await?;
    purge_steer_test_chat(&f, &turn, 0).await
}

#[tokio::test]
async fn expired_steer_released_by_closed_channel_allows_withdrawn_ordinary_purge() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "released-closed").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "release-closed").await?;
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    drop(receiver);
    assert_eq!(
        hand_off_purge_steer(&f, steer, &sender).await?,
        canterlot_hub::outbox::HandOff::Closed,
    );
    assert_steer_claim(&f, steer, false, 1).await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    dispatch_purge_second_input(&f, &turn).await?;
    withdraw_purge_second_input(&f, &turn).await?;
    purge_steer_test_chat(&f, &turn, 0).await
}

#[tokio::test]
async fn successful_steer_reclaim_keeps_paid_work_despite_stale_unsent_prefix() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "reclaimed-steer").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "reclaim-released").await?;
    release_steer_through_full_channel(&f, steer).await?;
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    assert_eq!(
        hand_off_purge_steer(&f, steer, &sender).await?,
        canterlot_hub::outbox::HandOff::Sent,
    );
    let frame = receiver.try_recv()?;
    assert!(matches!(
        frame.msg,
        Some(canterlot_proto::worker::v1::control_down::Msg::Command(command))
            if command.command_id == steer.to_string() && command.dispatch_attempt == 1
    ));
    assert_steer_claim(&f, steer, true, 1).await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    assert_eq!(
        input_state(&f, turn.second_input).await?,
        "acceptance_unconfirmed"
    );
    purge_steer_test_chat(&f, &turn, 1).await
}

#[tokio::test]
async fn expired_and_execution_ended_steers_allow_first_ordinary_purge() -> TestResult {
    let f = Fixture::new().await?;
    let mut turn = reserved_second_input(&f, "ended-steer").await?;
    let first = send_now(&f, turn.conversation, turn.second_input, "before-expiry").await?;
    release_steer_through_full_channel(&f, first).await?;
    expire_purge_steer(&f, first).await?;
    let second = send_now(&f, turn.conversation, turn.second_input, "before-end").await?;
    assert_ne!(first, second);
    finish_and_cover_purge_first_input(&f, &turn).await?;
    stop_steer_test_execution(&f, turn.execution).await?;
    assert_eq!(
        command_delivery(&f, second).await?,
        (
            "completed".into(),
            Some("dispatch_deferred".into()),
            1,
            Some(json!({"reason":"execution_ended"}))
        ),
    );

    let response = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/resume", turn.conversation),
            Some("resume-after-steer-end"),
            Some(json!({"continue_queue":true})),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    turn.execution = response.json::<Value>()["execution_id"]
        .as_str()
        .ok_or("resumed execution id")?
        .parse()?;
    f.confirm_start(turn.execution).await?;
    dispatch_purge_second_input(&f, &turn).await?;
    purge_steer_test_chat(&f, &turn, 0).await
}

#[tokio::test]
async fn expired_steer_with_missing_receipt_status_keeps_paid_work_after_purge() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "unknown-steer").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "unknown-expiry").await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    // Стенд воспроизводит неполную запись об исходе: причина и флаг завершения
    // сохранились, но вид квитанции неизвестен.
    sqlx::query("update commands set last_status=null where id=$1")
        .bind(steer)
        .execute(&f.pool)
        .await?;
    dispatch_purge_second_input(&f, &turn).await?;
    purge_steer_test_chat(&f, &turn, 1).await
}

#[tokio::test]
async fn expired_steer_with_late_transmission_fact_keeps_paid_work_after_purge() -> TestResult {
    use canterlot_proto::worker::v1::{InputTransmissionStarted, JournalOpened};

    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "late-steer-fact").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "late-expiry").await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    dispatch_purge_second_input(&f, &turn).await?;
    f.ingest_sj(
        Uuid::now_v7(),
        0,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: turn.execution.to_string(),
                generation: 1,
                supervisor_protocol_version: 1,
            }),
            Body::TransmissionStarted(InputTransmissionStarted {
                command_id: steer.to_string(),
                dispatch_attempt: 1,
                machine_time_ms: 1000,
            }),
        ],
    )
    .await?;
    assert_eq!(input_state(&f, turn.second_input).await?, "dispatched");
    let transmitted: Option<i64> =
        sqlx::query_scalar("select transmitted_machine_ms from inputs where id=$1")
            .bind(turn.second_input)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(transmitted, Some(1000));
    purge_steer_test_chat(&f, &turn, 1).await
}

enum WorkerSteerOutcome {
    BoundDeferral,
    UnboundDeferral,
    AdapterRejection,
}

async fn purge_after_authenticated_steer_outcome(outcome: WorkerSteerOutcome) -> TestResult {
    use canterlot_hub::ingest::{Ingest, IngestOutcome, JournalKind};
    use canterlot_proto::worker::v1::{
        CommandStored, InputDispatchDeferred, InputRejected, JournalOpened, JournalRecord,
        JournalRecords, RecordBody,
    };

    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "worker-deferred-steer").await?;
    let steer = send_now(&f, turn.conversation, turn.second_input, "worker-no-turn").await?;
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    assert_eq!(
        hand_off_purge_steer(&f, steer, &sender).await?,
        canterlot_hub::outbox::HandOff::Sent,
    );
    let Some(canterlot_proto::worker::v1::control_down::Msg::Command(command)) =
        receiver.try_recv()?.msg
    else {
        panic!("missing steer frame");
    };
    let Some(canterlot_proto::worker::v1::command::Kind::GoSteer(named)) = &command.kind else {
        panic!("wrong steer frame");
    };
    assert_eq!(
        named
            .steer
            .as_ref()
            .expect("steer")
            .expected_running_command_id,
        turn.first_command.to_string()
    );
    let stored = Ingest::new(f.pool.clone())
        .apply_batch(
            f.machine,
            &f.credential,
            JournalKind::Cj,
            &JournalRecords {
                journal_id: Uuid::now_v7().to_string(),
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(Body::CommandStored(CommandStored {
                            command_id: command.command_id.clone(),
                            dispatch_attempt: command.dispatch_attempt,
                            machine_time_ms: 1000,
                        })),
                    }),
                }],
            },
        )
        .await?;
    assert_eq!(stored, IngestOutcome::Committed { up_to_seq: 1 });
    assert_eq!(command_delivery(&f, steer).await?.0, "stored_on_machine");
    finish_and_cover_purge_first_input(&f, &turn).await?;
    let reason = "steer_no_turn";
    let (fact, status) = match outcome {
        WorkerSteerOutcome::AdapterRejection => (
            Body::InputRejected(InputRejected {
                command_id: command.command_id,
                dispatch_attempt: command.dispatch_attempt,
                reason: reason.into(),
            }),
            "explicit_rejection",
        ),
        WorkerSteerOutcome::BoundDeferral | WorkerSteerOutcome::UnboundDeferral => (
            Body::DispatchDeferred(InputDispatchDeferred {
                command_id: command.command_id,
                dispatch_attempt: command.dispatch_attempt,
                reason: reason.into(),
            }),
            "dispatch_deferred",
        ),
    };
    let journal = Uuid::now_v7();
    let mut prefix = Vec::new();
    if !matches!(outcome, WorkerSteerOutcome::UnboundDeferral) {
        prefix.push(Body::JournalOpened(JournalOpened {
            execution_id: command.execution_id,
            generation: command.execution_generation,
            supervisor_protocol_version: 1,
        }));
    }
    prefix.push(fact.clone());
    let seq = f.ingest_sj(journal, 0, prefix.clone()).await?;
    f.ingest_sj(journal, 0, prefix).await?;
    f.ingest_sj(journal, seq, vec![fact]).await?;
    assert_eq!(
        command_delivery(&f, steer).await?,
        (
            "completed".into(),
            Some(status.into()),
            1,
            Some(json!({"reason": reason}))
        ),
    );
    assert_eq!(input_state(&f, turn.second_input).await?, "queued");
    dispatch_purge_second_input(&f, &turn).await?;
    purge_steer_test_chat(&f, &turn, 1).await
}

#[tokio::test]
async fn authenticated_steer_no_turn_keeps_work_without_durable_attempt_fence() -> TestResult {
    purge_after_authenticated_steer_outcome(WorkerSteerOutcome::BoundDeferral).await
}

#[tokio::test]
async fn authenticated_unbound_steer_no_turn_produces_same_stored_outcome() -> TestResult {
    purge_after_authenticated_steer_outcome(WorkerSteerOutcome::UnboundDeferral).await
}

#[tokio::test]
async fn adapter_rejection_with_no_turn_text_keeps_paid_work_after_purge() -> TestResult {
    purge_after_authenticated_steer_outcome(WorkerSteerOutcome::AdapterRejection).await
}

#[tokio::test]
async fn repeated_auto_refusal_after_expired_unclaimed_steer_has_no_charge() -> TestResult {
    let f = Fixture::new().await?;
    let turn = reserved_second_input(&f, "forecast-steer").await?;
    let steer = send_now(
        &f,
        turn.conversation,
        turn.second_input,
        "expire-before-forecast",
    )
    .await?;
    finish_and_cover_purge_first_input(&f, &turn).await?;
    expire_purge_steer(&f, steer).await?;
    // Сохраняем ту же привязку и назначение, меняем только политику синтетического ввода.
    sqlx::query(
        "insert into go_account_permissions(owner_id,provider,account,auto_enabled)
       values ($1,'opencode',$2,true) on conflict(owner_id,provider,account)
       do update set auto_enabled=true",
    )
    .bind(f.owner)
    .bind(ACC_A)
    .execute(&f.pool)
    .await?;
    sqlx::query("update go_command_policies set intent='auto' where command_id=$1")
        .bind(turn.second_command)
        .execute(&f.pool)
        .await?;
    for attempt in [1, 2] {
        let outcome = dispatch_next_with_named_context(
            &f.pool,
            turn.conversation,
            gate(),
            Some(f.named_context()),
            Uuid::now_v7(),
        )
        .await?;
        assert!(
            matches!(outcome,DispatchOutcome::Dispatched{attempt:a,command_id,..}if attempt==a && command_id==turn.second_command),
            "{outcome:?}"
        );
        sqlx::query("insert into go_selection_settings(owner_id,turn_cost) values ($1,100) on conflict(owner_id) do update set turn_cost=100").bind(f.owner).execute(&f.pool).await?;
        let row = purge_command_row(&f, turn.second_command).await?;
        assert!(
            canterlot_hub::outbox::claim_for_send_for_named_context(
                &f.pool,
                &row,
                &gate().session_capabilities,
                f.named_context()
            )
            .await?
            .is_none()
        );
        assert_eq!(slot(&f, turn.conversation).await?, RunSlot::Free);
        assert_eq!(input_state(&f, turn.second_input).await?, "queued");
        sqlx::query("update go_selection_settings set turn_cost=0 where owner_id=$1")
            .bind(f.owner)
            .execute(&f.pool)
            .await?;
    }
    purge_steer_test_chat(&f, &turn, 0).await
}
