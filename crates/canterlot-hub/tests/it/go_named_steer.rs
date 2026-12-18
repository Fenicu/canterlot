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
    Ok(sqlx::query_as(
        "select state, completion_seq from quota_turn_assignments where turn_id=$1",
    )
    .bind(command)
    .fetch_one(&f.pool)
    .await?)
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
) -> Result<
    (String, Option<String>, i32, Option<Value>),
    Box<dyn std::error::Error + Send + Sync>,
> {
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
    let outcome = apply_input_receipt_in_tx(
        &mut tx,
        steer,
        1,
        InputReceipt::Accepted,
        correlation,
    )
    .await?;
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
    assert_eq!((delivery.as_str(), last_status, result), ("held", None, None));

    assert!(matches!(
        apply_input_receipt(
            &f.pool,
            steer,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await?,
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
            3,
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
    let duplicate = apply_input_receipt(
        &f.pool,
        steer,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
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
        pauses.as_array().is_some_and(|reasons| reasons.iter().any(|reason| {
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
    assert_eq!(input_state(&f, turn.second_input).await?, "acceptance_unconfirmed");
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
        apply_input_receipt(
            &f.pool,
            steer,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await?,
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
            3,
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
        apply_input_receipt(
            &f.pool,
            steer,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Ignored(Ignored::Terminal) | ApplyOutcome::Ignored(Ignored::NotMonotonic)
    ));
    assert_eq!(
        assignment_details(&f, turn.second_command).await?,
        ("cancelled".into(), None, false, true)
    );
    assert_eq!(workload(&f).await?.active_paid, 1);
    Ok(())
}
