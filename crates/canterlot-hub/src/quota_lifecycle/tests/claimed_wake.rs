use super::*;
use crate::{
    ingest::{Ingest, IngestOutcome, JournalKind},
    outbox::HandOff,
};
use canterlot_proto::worker::v1::{
    Command, ControlDown, InputDispatchDeferred, JournalOpened, JournalRecord, JournalRecords,
    RecordBody, command, control_down, record_body::Body,
};
use tokio::sync::mpsc;

struct ClaimedWake {
    wake: RealRefusedWake,
    _lease: crate::session::TestLease,
    context: go_named::NamedValidationContext,
    input_id: Uuid,
    first: Claim,
}

impl ClaimedWake {
    async fn dispatch(
        pool: &PgPool,
        conversation: Uuid,
        context: &go_named::NamedValidationContext,
    ) -> ValueResult<DispatchOutcome> {
        Ok(crate::delivery::dispatch::dispatch_next_with_named_context(
            pool,
            conversation,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
            },
            Some(context.clone()),
            Uuid::now_v7(),
        )
        .await?)
    }

    async fn new(pool: &PgPool) -> ValueResult<Self> {
        Self::new_with_reading_age(pool, Duration::zero()).await
    }

    async fn new_with_reading_age(pool: &PgPool, age: Duration) -> ValueResult<Self> {
        let wake = real_refused_wake(pool).await?;
        let (lease, context) = fire_named_wake_with_policy_at(pool, &wake, Utc::now() - age).await?;
        let input_id: Uuid = sqlx::query_scalar(
            "select (result->>'input_id')::uuid from scheduled_jobs where id=$1 and state='fired'",
        )
        .bind(wake.job.id)
        .fetch_one(pool)
        .await?;
        let outcome = Self::dispatch(pool, wake.turn.conversation, &context).await?;
        let DispatchOutcome::Dispatched {
            input_id: dispatched,
            command_id,
            attempt: 1,
            ..
        } = outcome
        else {
            panic!("wake dispatch expected: {outcome:?}");
        };
        assert_eq!(dispatched, input_id);
        let first = claim_named(pool, command_id, &context)
            .await?
            .expect("fresh wake claim");
        assert!(first.newly_claimed);
        assert_eq!(first.row.kind, "go_input");
        let before = wake_state(pool, input_id).await?;
        assert_eq!(before.input_state, "dispatched");
        assert_eq!(before.command_state, "pending");
        assert_eq!(before.turn_state, "assigned");
        assert_eq!(before.transmission_started_at, None);
        assert!(before.dispatch_claimed_at.is_some());
        Ok(Self {
            wake,
            _lease: lease,
            context,
            input_id,
            first,
        })
    }

    async fn interrupt(&self, pool: &PgPool) -> ValueResult<Uuid> {
        let control::StopOutcome::Requested {
            withdraw_command_id: Some(withdraw),
            ..
        } = control::request_stop(
            pool,
            self.wake.turn.owner,
            self.wake.turn.conversation,
            "interrupt-claimed-named-wake",
            Uuid::now_v7(),
        )
        .await?
        else {
            panic!("expected withdrawal of the claimed wake");
        };
        let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
            .bind(withdraw)
            .fetch_one(pool)
            .await?;
        assert_eq!(row.payload["target_command_id"], json!(self.first.row.id));
        assert_eq!(row.payload["target_dispatch_attempt"], 1);
        Ok(withdraw)
    }

    async fn send(&self, pool: &PgPool, sender: &mpsc::Sender<ControlDown>) -> HandOff {
        let command = outbox::to_proto(&self.first.row).expect("named frame");
        assert!(matches!(command.kind, Some(command::Kind::GoInput(_))));
        outbox::hand_off(
            pool,
            &self.first.row,
            command,
            sender,
            self.first.newly_claimed,
        )
        .await
    }

    fn assert_frame(&self, frame: ControlDown) -> Command {
        let Some(control_down::Msg::Command(sent)) = frame.msg else {
            panic!("expected named command at transport boundary");
        };
        assert_eq!(sent.command_id, self.first.row.id.to_string());
        assert_eq!(sent.dispatch_attempt, 1);
        assert!(matches!(sent.kind, Some(command::Kind::GoInput(_))));
        sent
    }
}

#[tokio::test]
async fn named_claimed_wake_cannot_handoff_after_interrupt() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = ClaimedWake::new(&pool).await?;
    let (tx, mut rx) = mpsc::channel(1);

    wake.interrupt(&pool).await?;
    let outcome = wake.send(&pool, &tx).await;
    let delivered = rx.try_recv().ok().map(|message| wake.assert_frame(message));
    assert!(
        delivered.is_none() && outcome != HandOff::Sent,
        "Interrupt committed before handoff, but transport accepted the exact named wake: {outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn named_claimed_wake_closed_during_interrupt_cannot_reissue() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = ClaimedWake::new(&pool).await?;
    let (tx, rx) = mpsc::channel(1);
    drop(rx);

    wake.interrupt(&pool).await?;
    let outcome = wake.send(&pool, &tx).await;
    assert_ne!(outcome, HandOff::Sent);
    let released = wake_state(&pool, wake.input_id).await?;
    if outcome == HandOff::Closed {
        assert_eq!(released.dispatch_claimed_at, None);
    }
    let retry = claim_named(&pool, wake.first.row.id, &wake.context).await?;
    if let Some(retry) = &retry {
        assert!(retry.newly_claimed);
        assert_eq!(retry.row.dispatch_attempt, 1);
    }
    let after = wake_state(&pool, wake.input_id).await?;
    assert!(
        retry.is_none(),
        "named wake reclaimed following {outcome:?}: released={released:?} reclaimed={after:?}"
    );
    Ok(())
}

#[tokio::test]
async fn named_claimed_wake_deferral_after_interrupt_cannot_requeue() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = ClaimedWake::new(&pool).await?;
    let pair = crate::quota_identity::QuotaPair::new(GO_SUBSCRIPTION, "go-primary").unwrap();
    let workload = {
        let mut conn = pool.acquire().await?;
        quota_turns::turn_workload_in_tx(&mut conn, wake.wake.turn.owner, &pair).await?
    };
    assert!(workload.active_paid > 0);
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(wake.send(&pool, &tx).await, HandOff::Sent);
    let sent = wake.assert_frame(rx.try_recv()?);
    let withdraw_id = wake.interrupt(&pool).await?;

    let seed = crate::testkit::Seed {
        owner_id: wake.wake.turn.owner,
        machine_id: wake.wake.turn.machine,
        conversation_id: wake.wake.turn.conversation,
    };
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: [
            Body::JournalOpened(JournalOpened {
                execution_id: sent.execution_id,
                generation: sent.execution_generation,
                supervisor_protocol_version: 1,
            }),
            Body::DispatchDeferred(InputDispatchDeferred {
                command_id: sent.command_id,
                dispatch_attempt: sent.dispatch_attempt,
                reason: "execution_stopped".into(),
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
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &batch
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let after = wake_state(&pool, wake.input_id).await?;
    let queue: crate::delivery::LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    let withdraw_state: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(withdraw_id)
            .fetch_one(&pool)
            .await?;
    let current_workload = {
        let mut conn = pool.acquire().await?;
        quota_turns::turn_workload_in_tx(&mut conn, seed.owner_id, &pair).await?
    };
    assert_eq!(queue.slot()?, RunSlot::Free);
    assert_eq!(withdraw_state, "completed");
    assert_eq!(after.dispatch_attempt, 1);
    assert_eq!(after.transmission_started_at, None);
    assert!(
        after.input_state == "cancelled"
            && after.command_state == "completed"
            && after.turn_state == "cancelled"
            && current_workload.active_paid + 1 == workload.active_paid
            && current_workload.awaiting_reflection_paid == workload.awaiting_reflection_paid,
        "deferral restored the exact named wake: {after:?}; workload={workload:?}->{current_workload:?}"
    );
    Ok(())
}

#[tokio::test]
async fn named_wake_closed_before_interrupt_is_retired_by_release_after_interrupt() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = ClaimedWake::new(&pool).await?;
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    assert_eq!(
        outbox::test_hand_off_before_release(
            &pool,
            &wake.first.row,
            outbox::to_proto(&wake.first.row)?,
            &tx,
            None,
        )
        .await?,
        HandOff::Closed
    );
    let withdraw = wake.interrupt(&pool).await?;
    outbox::test_release_claim(&pool, &wake.first.row).await;

    let after = wake_state(&pool, wake.input_id).await?;
    let queue: crate::delivery::LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1")
            .bind(wake.wake.turn.conversation)
            .fetch_one(&pool)
            .await?;
    let withdraw_state: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(withdraw)
            .fetch_one(&pool)
            .await?;
    assert_eq!(queue.slot()?, RunSlot::Free);
    assert_eq!(after.dispatch_attempt, 1);
    assert_eq!(after.dispatch_claimed_at, None);
    assert_eq!(after.proven_unsent_through, 1);
    assert_eq!(after.input_state, "cancelled");
    assert_eq!(after.command_state, "completed");
    assert_eq!(after.turn_state, "cancelled");
    assert_eq!(after.transmission_started_at, None);
    assert_eq!(withdraw_state, "completed");
    Ok(())
}

#[path = "review_509.rs"]
mod review_509;
