use super::*;
use canterlot_hub::{
    config::HubTimers,
    ingest::{Ingest, IngestOutcome, JournalKind},
};
use canterlot_proto::worker::v1::{
    Command, ControlDown, InputWithdrawn, JournalOpened, JournalRecord, JournalRecords, RecordBody,
    WithdrawRefused, command, record_body::Body,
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

async fn handed_wake_with_withdrawal(f: &Fixture) -> (InputStatus, Command, Uuid) {
    let (input, first) = claimed_wake(f).await;
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(send(f, &first, &tx).await, HandOff::Sent);
    let delivered = frame(rx.try_recv().unwrap());
    let withdraw_id = interrupt(f).await.expect("exact withdrawal");
    let withdraw: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(withdraw_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let withdraw = outbox::claim_for_send(&f.pool, &withdraw)
        .await
        .unwrap()
        .expect("withdrawal claim");
    assert_eq!(send(f, &withdraw, &tx).await, HandOff::Sent);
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

    (input, delivered, withdraw_id)
}

fn wake_journal(delivered: Command, facts: impl IntoIterator<Item = Body>) -> JournalRecords {
    JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: std::iter::once(Body::JournalOpened(JournalOpened {
            execution_id: delivered.execution_id,
            generation: delivered.execution_generation,
            supervisor_protocol_version: 1,
        }))
        .chain(facts)
        .enumerate()
        .map(|(i, body)| JournalRecord {
            seq: i as u64 + 1,
            body: Some(RecordBody { body: Some(body) }),
        })
        .collect(),
    }
}

#[tokio::test]
async fn claimed_wake_withdrawal_after_interrupt_cannot_requeue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let (input, delivered, withdraw_id) = handed_wake_with_withdrawal(&f).await;
    let fact = Body::InputWithdrawn(InputWithdrawn {
        command_id: delivered.command_id.clone(),
        dispatch_attempt: delivered.dispatch_attempt,
    });
    let batch = wake_journal(delivered, [fact]);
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

    sqlx::query(
        "update scheduled_jobs set updated_at=clock_timestamp()-interval '31 days' where id=$1",
    )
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

#[tokio::test]
async fn replaced_connection_cannot_accept_a_held_wake_frame() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let (input, first) = claimed_wake(&f).await;
    let registry = Registry::new(HubTimers::default());
    let capabilities = ["pilot_v1".into()];
    let mut lease = registry.connect_for_tests_with_credential(
        f.seed.machine_id,
        &capabilities,
        credential.clone(),
    );
    let old_connection = registry.connection_id(f.seed.machine_id).unwrap();
    let old_sender = registry.command_sender(f.seed.machine_id).unwrap();
    let (_, spare) = mpsc::channel(1);
    let mut old_receiver = std::mem::replace(lease.commands(), spare);
    drop(lease);
    let _current =
        registry.connect_for_tests_with_credential(f.seed.machine_id, &capabilities, credential);
    assert_ne!(
        registry.connection_id(f.seed.machine_id),
        Some(old_connection)
    );

    let outcome = outbox::test_hand_off_before_release(
        &f.pool,
        &first.row,
        outbox::to_proto(&first.row).unwrap(),
        &old_sender,
        Some((&registry, old_connection)),
    )
    .await
    .unwrap();
    assert!(old_receiver.try_recv().is_err());
    assert_eq!(outcome, HandOff::Suppressed);
    outbox::test_release_claim(&f.pool, &first.row).await;
    let released = input_status(&f, input.id).await;
    assert_eq!(released.state, "dispatched");
    assert_eq!(released.dispatch_claimed_at, None);
    let retry = claim(&f, &input).await.expect("unrevoked wake can reclaim");
    assert!(retry.newly_claimed);
}

#[sqlx::test(migrations = false)]
async fn quota_wake_migration_backfills_only_proven_inputs_and_refuses_downgrade(pool: PgPool) {
    use canterlot_hub::db::{MIGRATOR, SchemaNewer, schema_newer_than};
    let through = |version| sqlx::migrate::Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let old = through(228);
    let old_version = old.iter().map(|migration| migration.version).max().unwrap();
    old.run(&pool).await.unwrap();
    let seed = canterlot_hub::testkit::seed(&pool).await;
    let mut cases = Vec::new();
    for (kind, exact) in [("wake", true), ("message", false), ("wake", false)] {
        let job = Uuid::now_v7();
        let input = canterlot_hub::delivery::submit_input(
            &pool,
            canterlot_hub::delivery::SubmitInput {
                owner_id: seed.owner_id,
                conversation_id: seed.conversation_id,
                idempotency_key: format!("wake:{job}"),
                content: vec![canterlot_hub::delivery::ContentBlock::Text {
                    text: "test".into(),
                }],
                received_at: now(),
                correlation_id: Uuid::now_v7(),
                origin: Some(json!({"kind":"event","event":{"kind":"limit_resumed"}})),
            },
        )
        .await
        .unwrap();
        let result_id = if kind == "wake" && !exact {
            Uuid::now_v7()
        } else {
            input.input_id
        };
        sqlx::query(
            "insert into scheduled_jobs (id,kind,owner_id,conversation_id,run_at,state,payload,result)
             values ($1,$2,$3,$4,now(),'fired','{}',$5)",
        )
        .bind(job)
        .bind(kind)
        .bind(seed.owner_id)
        .bind(seed.conversation_id)
        .bind(json!({"input_id": result_id}))
        .execute(&pool)
        .await
        .unwrap();
        cases.push((input.input_id, exact.then_some(job)));
    }
    through(229).run(&pool).await.unwrap();
    assert_eq!(
        schema_newer_than(&pool, &old).await.unwrap(),
        Some(SchemaNewer {
            from: 229,
            to: old_version
        }),
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(229))
    ));
    for (input, job) in cases {
        let row: (Option<Uuid>, bool, i32, String) = sqlx::query_as(
            "select quota_wake_job_id, quota_wake_revoked_at is not null, quota_wake_no_transmit_through, state
               from inputs where id=$1",
        )
        .bind(input)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (job, false, 0, "queued".into()));
    }
}

#[tokio::test]
async fn revoked_wake_refusal_conflicts_with_later_withdrawal() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let (input, delivered, withdraw_id) = handed_wake_with_withdrawal(&f).await;
    let refused = Body::WithdrawRefused(WithdrawRefused {
        command_id: delivered.command_id.clone(),
        dispatch_attempt: delivered.dispatch_attempt,
        reason: "too_late".into(),
    });
    let conflicting = Body::InputWithdrawn(InputWithdrawn {
        command_id: delivered.command_id.clone(),
        dispatch_attempt: delivered.dispatch_attempt,
    });
    let before = input_status(&f, input.id).await;
    let journal = wake_journal(delivered, [refused, conflicting]);
    assert_eq!(
        Ingest::new(f.pool.clone())
            .apply_batch(f.seed.machine_id, &credential, JournalKind::Sj, &journal)
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 3 },
    );
    let result: Value = sqlx::query_scalar("select result from commands where id=$1")
        .bind(withdraw_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(result["refused"], "too_late");
    let after = input_status(&f, input.id).await;
    assert_eq!(after.state, before.state);
    assert_eq!(after.delivery_state, before.delivery_state);
    assert_eq!(after.dispatch_claimed_at, before.dispatch_claimed_at);
    assert!(claim(&f, &input).await.is_none());
}

#[path = "review_509.rs"]
mod review_509;
