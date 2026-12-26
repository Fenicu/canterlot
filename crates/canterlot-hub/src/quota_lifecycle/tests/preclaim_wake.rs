use super::*;
use crate::{
    delivery::control,
    model::{HoldReason, PauseReason, RunSlot},
    outbox::{self, Claim, CommandRow},
};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Queued,
    Dispatched,
    Released,
    Reclaimed,
}

#[derive(sqlx::FromRow, Debug)]
struct WakeState {
    input_state: String,
    command_state: String,
    dispatch_attempt: i32,
    dispatch_claimed_at: Option<DateTime<Utc>>,
    proven_unsent_through: i32,
    turn_state: String,
    transmission_started_at: Option<DateTime<Utc>>,
}

async fn wake_state(pool: &PgPool, input_id: Uuid) -> Result<WakeState, sqlx::Error> {
    sqlx::query_as(
        "select i.state as input_state, c.delivery_state as command_state,
                c.dispatch_attempt, c.dispatch_claimed_at, c.proven_unsent_through,
                t.state as turn_state, t.transmission_started_at
           from inputs i join commands c on c.id=i.command_id
           join quota_turn_assignments t on t.turn_id=c.id where i.id=$1",
    )
    .bind(input_id)
    .fetch_one(pool)
    .await
}

async fn claim_named(
    pool: &PgPool,
    command_id: Uuid,
    context: &go_named::NamedValidationContext,
) -> Result<Option<Claim>, sqlx::Error> {
    let row: CommandRow = sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await?;
    outbox::claim_for_send_for_named_context(
        pool,
        &row,
        &["pilot_v1".to_owned(), "go_execution_v1".to_owned()],
        context.clone(),
    )
    .await
}

async fn named_preclaim_control(pool: &PgPool, boundary: Boundary, stop: bool) -> TestResult {
    let wake = real_refused_wake(pool).await?;
    let (_lease, context) = fire_named_wake_with_policy(pool, &wake).await?;
    let result: Value =
        sqlx::query_scalar("select result from scheduled_jobs where id=$1 and state='fired'")
            .bind(wake.job.id)
            .fetch_one(pool)
            .await?;
    let input_id: Uuid = serde_json::from_value(result["input_id"].clone())?;
    let (command_id, key, origin, owner_authored): (Uuid, String, Value, bool) = sqlx::query_as(
        "select command_id,idempotency_key,origin,owner_authored from inputs where id=$1",
    )
    .bind(input_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(key, format!("wake:{}", wake.job.id));
    assert_eq!(origin["kind"], "event");
    assert_eq!(origin["event"]["kind"], "limit_resumed");
    assert!(!owner_authored);
    let queued = wake_state(pool, input_id).await?;
    assert_eq!(queued.input_state, "queued");
    assert_eq!(queued.command_state, "held");
    assert_eq!(queued.dispatch_attempt, 0);
    assert_eq!(queued.turn_state, "assigned");
    let pair = crate::quota_identity::QuotaPair::new(GO_SUBSCRIPTION, "go-primary").unwrap();
    let workload = {
        let mut conn = pool.acquire().await?;
        quota_turns::turn_workload_in_tx(&mut conn, wake.turn.owner, &pair).await?
    };
    assert!(workload.active_paid >= 1);

    if boundary != Boundary::Queued {
        let outcome = crate::delivery::dispatch::dispatch_next_with_named_context(
            pool,
            wake.turn.conversation,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
            },
            Some(context.clone()),
            Uuid::now_v7(),
        )
        .await?;
        assert!(
            matches!(
                outcome,
                DispatchOutcome::Dispatched { input_id: i, command_id: c, attempt: 1, .. }
                    if i == input_id && c == command_id
            ),
            "{outcome:?}"
        );
    }
    if matches!(boundary, Boundary::Released | Boundary::Reclaimed) {
        let fresh = claim_named(pool, command_id, &context)
            .await?
            .expect("first claim");
        assert!(fresh.newly_claimed);
        outbox::test_release_claim(pool, &fresh.row).await;
        let released = wake_state(pool, input_id).await?;
        assert!(released.dispatch_claimed_at.is_none());
        assert_eq!(released.proven_unsent_through, 1);
    }
    if boundary == Boundary::Reclaimed {
        let fresh = claim_named(pool, command_id, &context)
            .await?
            .expect("fresh reclaim");
        assert!(fresh.newly_claimed);
    }

    let before = wake_state(pool, input_id).await?;
    assert_eq!(before.transmission_started_at, None);
    assert_eq!(
        before.dispatch_claimed_at.is_some(),
        boundary == Boundary::Reclaimed
    );
    let extra_hold = json!([HoldReason::ContextMaintenance]);
    sqlx::query("update queue_state set hold_reasons=hold_reasons || $2 where conversation_id=$1")
        .bind(wake.turn.conversation)
        .bind(&extra_hold)
        .execute(pool)
        .await?;
    if stop {
        let outcome = control::request_stop_execution(
            pool,
            wake.turn.owner,
            wake.turn.conversation,
            false,
            "owner-stop-named",
            Uuid::now_v7(),
        )
        .await?;
        assert!(matches!(
            outcome,
            control::StopExecutionOutcome::Requested { force: false, .. }
        ));
    } else {
        control::request_stop(
            pool,
            wake.turn.owner,
            wake.turn.conversation,
            "owner-interrupt-named",
            Uuid::now_v7(),
        )
        .await?;
    }
    let queue: crate::delivery::LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1")
            .bind(wake.turn.conversation)
            .fetch_one(pool)
            .await?;
    assert!(
        queue
            .hold_reasons
            .0
            .contains(&HoldReason::ContextMaintenance)
    );
    assert_eq!(queue.pause_reasons.0.contains(&PauseReason::UserStop), stop);
    let slot = queue.slot()?;
    let after = wake_state(pool, input_id).await?;
    let current_workload = {
        let mut conn = pool.acquire().await?;
        quota_turns::turn_workload_in_tx(&mut conn, wake.turn.owner, &pair).await?
    };
    eprintln!(
        "job={} input={input_id} command={command_id} before={before:?} after={after:?} slot={slot:?} workload={workload:?}->{current_workload:?}",
        wake.job.id
    );

    if boundary == Boundary::Reclaimed {
        assert_eq!(
            before.proven_unsent_through, 1,
            "named reclaim keeps the prefix"
        );
        assert_eq!(after.dispatch_claimed_at, before.dispatch_claimed_at);
        assert_eq!(after.input_state, "dispatched");
        assert_eq!(after.turn_state, "assigned");
        assert_eq!(
            slot,
            RunSlot::Dispatching {
                input_id,
                attempt: 1
            }
        );
        assert_eq!(current_workload, workload);
    } else {
        assert!(
            after.input_state == "cancelled"
                && after.command_state == "completed"
                && after.turn_state == "cancelled"
                && after.dispatch_claimed_at.is_none()
                && slot == RunSlot::Free
                && current_workload.active_paid + 1 == workload.active_paid,
            "owner control left a proven-unissued named wake eligible or reserved: {after:?}"
        );
        assert!(claim_named(pool, command_id, &context).await?.is_none());
    }
    assert_eq!(after.dispatch_attempt, before.dispatch_attempt);
    assert_eq!(after.transmission_started_at, None);
    Ok(())
}

#[tokio::test]
async fn named_queued_wake_is_settled_by_interrupt() -> TestResult {
    let pool = crate::testkit::db().await;
    named_preclaim_control(&pool, Boundary::Queued, false).await
}

#[tokio::test]
async fn named_queued_wake_is_settled_by_stop() -> TestResult {
    let pool = crate::testkit::db().await;
    named_preclaim_control(&pool, Boundary::Queued, true).await
}

#[tokio::test]
async fn named_dispatched_wake_releases_slot_and_reservation_on_interrupt() -> TestResult {
    let pool = crate::testkit::db().await;
    named_preclaim_control(&pool, Boundary::Dispatched, false).await
}

#[tokio::test]
async fn named_released_fresh_wake_releases_slot_and_reservation_on_stop() -> TestResult {
    let pool = crate::testkit::db().await;
    named_preclaim_control(&pool, Boundary::Released, true).await
}

#[tokio::test]
async fn named_reclaimed_wake_keeps_charge_despite_stale_unsent_prefix() -> TestResult {
    let pool = crate::testkit::db().await;
    named_preclaim_control(&pool, Boundary::Reclaimed, false).await
}

#[path = "claimed_wake.rs"]
mod claimed_wake;
