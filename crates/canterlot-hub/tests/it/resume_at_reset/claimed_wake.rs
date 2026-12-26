use super::*;
use canterlot_hub::{
    config::HubTimers,
    ingest::{Ingest, IngestOutcome, JournalKind},
};
use canterlot_proto::worker::v1::{
    Command, ControlDown, InputWithdrawn, JournalOpened, JournalRecord, JournalRecords, RecordBody,
    command, record_body::Body,
};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

async fn claimed_wake(f: &Fixture) -> (InputStatus, Claim) {
    let execution = live(f).await;
    let wake = arm_wake(f, execution).await;
    let input = fire_wake(f, &wake).await;
    assert_dispatched(f, &input).await;
    let first = claim(f, &input).await.expect("fresh claim before control");
    assert!(first.newly_claimed);
    assert!(
        input_status(f, input.id)
            .await
            .dispatch_claimed_at
            .is_some()
    );
    (input, first)
}

fn frame(frame: ControlDown) -> Command {
    let Some(control_down::Msg::Command(command)) = frame.msg else {
        panic!("expected command at transport boundary");
    };
    command
}

async fn send(f: &Fixture, claim: &Claim, sender: &mpsc::Sender<ControlDown>) -> HandOff {
    outbox::hand_off(
        &f.pool,
        &claim.row,
        outbox::to_proto(&claim.row).unwrap(),
        sender,
        claim.newly_claimed,
    )
    .await
}

async fn synthetic_credential(f: &Fixture) -> Vec<u8> {
    let credential = f.seed.credential_digest();
    sqlx::query("insert into machine_credentials (machine_id, token_sha256) values ($1,$2)")
        .bind(f.seed.machine_id)
        .bind(&credential)
        .execute(&f.pool)
        .await
        .unwrap();
    credential
}

#[tokio::test]
async fn claimed_wake_cannot_handoff_after_stop() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let (input, first) = claimed_wake(&f).await;
    let (tx, mut rx) = mpsc::channel(1);

    stop(&f).await;
    let outcome = send(&f, &first, &tx).await;
    let delivered = rx.try_recv().ok().map(frame);
    if let Some(sent) = &delivered {
        assert_eq!(sent.command_id, input.command_id.to_string());
        assert_eq!(sent.dispatch_attempt, 1);
    }
    assert!(
        delivered.is_none() && outcome != HandOff::Sent,
        "Stop committed before handoff, but transport accepted the exact wake: {outcome:?}"
    );
}

async fn retry_after_failed_handoff(pool: PgPool, close: bool) {
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let (input, first) = claimed_wake(&f).await;
    let timers = HubTimers::default();
    let registry = Registry::new(timers.clone());
    let mut lease = registry.connect_for_tests_with_credential(
        f.seed.machine_id,
        &["pilot_v1".into()],
        credential,
    );
    let (tx, mut rx) = mpsc::channel(1);
    if close {
        rx.close();
    } else {
        tx.try_send(ControlDown { msg: None }).unwrap();
    }

    assert!(interrupt(&f).await.is_some());
    let outcome = send(&f, &first, &tx).await;
    assert_ne!(outcome, HandOff::Sent);
    if !close {
        assert!(rx.try_recv().unwrap().msg.is_none());
    }
    let released = input_status(&f, input.id).await;
    let expected = if close {
        HandOff::Closed
    } else {
        HandOff::Full
    };
    if outcome == expected {
        assert_eq!(released.dispatch_claimed_at, None);
    }
    eprintln!("handoff {outcome:?} after Interrupt: {released:?}");

    // Сам outbox начинает следующий обход с доступным каналом.
    let (shutdown, signal) = watch::channel(false);
    let runner = tokio::spawn(outbox::run(f.pool.clone(), registry, timers, signal));
    let message = tokio::time::timeout(Duration::from_secs(10), lease.commands().recv()).await;
    shutdown.send(true).unwrap();
    runner.await.unwrap();
    let sent = frame(
        message
            .expect("outbox must send the wake or control")
            .unwrap(),
    );
    let after = input_status(&f, input.id).await;
    eprintln!(
        "first frame={} attempt={} wake={after:?}",
        sent.command_id, sent.dispatch_attempt
    );
    assert_ne!(
        sent.command_id,
        input.command_id.to_string(),
        "outbox sent the revoked wake on the next sweep after {outcome:?}"
    );
    assert!(matches!(sent.kind, Some(command::Kind::Interrupt(_))));
}

#[tokio::test]
async fn claimed_wake_full_during_interrupt_cannot_reissue() {
    let pool = canterlot_hub::testkit::db().await;
    retry_after_failed_handoff(pool, false).await;
}

#[tokio::test]
async fn claimed_wake_closed_during_interrupt_cannot_reissue() {
    let pool = canterlot_hub::testkit::db().await;
    retry_after_failed_handoff(pool, true).await;
}

#[tokio::test]
async fn claimed_wake_withdrawal_after_interrupt_cannot_requeue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let (input, first) = claimed_wake(&f).await;
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(send(&f, &first, &tx).await, HandOff::Sent);
    let delivered = frame(rx.try_recv().unwrap());
    let withdraw_id = interrupt(&f).await.expect("exact withdrawal");
    let withdraw: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(withdraw_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let withdraw = outbox::claim_for_send(&f.pool, &withdraw)
        .await
        .unwrap()
        .expect("withdrawal claim");
    assert_eq!(send(&f, &withdraw, &tx).await, HandOff::Sent);
    let request = frame(rx.try_recv().unwrap());
    assert_eq!(request.command_id, withdraw_id.to_string());
    assert!(matches!(
        request.kind,
        Some(command::Kind::WithdrawInput(_))
    ));
    assert_eq!(
        withdraw.row.payload["target_command_id"],
        json!(input.command_id)
    );
    assert_eq!(withdraw.row.payload["target_dispatch_attempt"], 1);

    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: [
            Body::JournalOpened(JournalOpened {
                execution_id: delivered.execution_id,
                generation: delivered.execution_generation,
                supervisor_protocol_version: 1,
            }),
            Body::InputWithdrawn(InputWithdrawn {
                command_id: delivered.command_id,
                dispatch_attempt: delivered.dispatch_attempt,
            }),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, body)| JournalRecord {
            seq: i as u64 + 1,
            body: Some(RecordBody { body: Some(body) }),
        })
        .collect(),
    };
    assert_eq!(
        Ingest::new(f.pool.clone())
            .apply_batch(f.seed.machine_id, &credential, JournalKind::Sj, &batch)
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let after = input_status(&f, input.id).await;
    let slot: (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot, run_slot_input_id, run_slot_attempt from queue_state where conversation_id=$1",
    )
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let control_state: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(withdraw_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(slot, ("free".into(), None, None));
    assert_eq!(control_state, "completed");
    assert_eq!(after.dispatch_attempt, 1);
    let next = dispatch(&f).await;
    eprintln!("after matching withdrawal: {after:?}; next={next:?}");
    assert_eq!(after.state, "cancelled", "withdrawal restored revoked wake");
    assert_eq!(after.delivery_state, "completed");
    assert!(matches!(next, DispatchOutcome::Empty), "{next:?}");
}

#[tokio::test]
async fn wake_sent_before_stop_keeps_failed_replay_and_late_acceptance_evidence() {
    use canterlot_hub::{
        delivery::receipts::{ApplyOutcome, InputReceipt, apply_input_receipt},
        model::InputState,
    };

    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let (input, first) = claimed_wake(&f).await;
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(send(&f, &first, &tx).await, HandOff::Sent);
    let sent = frame(rx.try_recv().unwrap());
    assert_eq!(sent.command_id, input.command_id.to_string());
    assert_eq!(sent.dispatch_attempt, 1);
    let before = input_status(&f, input.id).await;
    assert!(before.dispatch_claimed_at.is_some());

    // Повтор возможен на новом подключении до квитанции о хранении.
    let replay = claim(&f, &input).await.expect("pending prior claim");
    assert!(!replay.newly_claimed);
    assert_eq!(replay.row.id, first.row.id);
    assert_eq!(replay.row.dispatch_attempt, first.row.dispatch_attempt);
    drop(rx);
    assert_eq!(send(&f, &replay, &tx).await, HandOff::Closed);

    stop(&f).await;
    let after = input_status(&f, input.id).await;
    assert_eq!(after.dispatch_claimed_at, before.dispatch_claimed_at);
    assert_eq!(after.state, "dispatched");
    assert_eq!(after.delivery_state, "pending");
    let prefix: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(input.command_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(prefix, 0);

    for (receipt, input_state) in [
        (
            InputReceipt::AcceptanceUndetermined,
            InputState::AcceptanceUnconfirmed,
        ),
        (InputReceipt::Accepted, InputState::Accepted),
    ] {
        assert_eq!(
            apply_input_receipt(
                &f.pool,
                input.command_id,
                after.dispatch_attempt,
                receipt,
                Uuid::now_v7(),
            )
            .await
            .unwrap(),
            ApplyOutcome::Applied { input_state }
        );
    }
    let accepted = input_status(&f, input.id).await;
    assert_eq!(accepted.state, "accepted");
    assert_eq!(accepted.delivery_state, "completed");
}

#[tokio::test]
async fn wake_provenance_survives_fired_job_cleanup() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;

    sqlx::query("update scheduled_jobs set updated_at=clock_timestamp()-interval '31 days' where id=$1")
        .bind(wake.id)
        .execute(&f.pool)
        .await
        .unwrap();
    Scheduler::new(f.pool.clone(), Dispatcher::channel().0, Default::default())
        .maintenance()
        .await
        .unwrap();
    assert!(
        !sqlx::query_scalar::<_, bool>("select exists(select 1 from scheduled_jobs where id=$1)")
            .bind(wake.id)
            .fetch_one(&f.pool)
            .await
            .unwrap()
    );
    interrupt(&f).await;
    assert_no_first_claim(&f, &wake, &input).await;
}
