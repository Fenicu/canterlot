use super::*;

async fn slot(f: &Fixture) -> (String, Option<Uuid>, Option<i32>) {
    sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn exact_pending(f: &Fixture, input: &InputStatus) -> i64 {
    sqlx::query_scalar(
        "select count(*) from commands where target_command_id=$1
           and kind in ('withdraw_input','cancel_input') and delivery_state<>'completed'",
    )
    .bind(input.command_id)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn queued_ids(f: &Fixture) -> Vec<Uuid> {
    canterlot_hub::snapshot::conversation(&f.pool, f.seed.owner_id, f.seed.conversation_id, 10)
        .await
        .unwrap()
        .unwrap()
        .data
        .queue
        .queued
        .into_iter()
        .map(|input| input.id)
        .collect()
}

async fn reserve(f: &Fixture, used: u16, at: DateTime<Utc>, reset: DateTime<Utc>) {
    observe(f, "claude", Window::Weekly, used, Some(reset), at).await;
    tick(&f.pool, at).await;
}

async fn block_before_claim(f: &Fixture, input: &InputStatus, attempt: i32) {
    let before = input_status(f, input.id).await;
    assert_eq!(before.dispatch_attempt, attempt);
    assert_eq!(before.dispatch_claimed_at, None);
    assert_eq!(
        exact_pending(f, input).await,
        1,
        "reserve asked to withdraw"
    );
    assert!(claim(f, input).await.is_none());
    let after = input_status(f, input.id).await;
    let (status, result): (String, Value) =
        sqlx::query_as("select last_status,result from commands where id=$1")
            .bind(input.command_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(status, "dispatch_deferred");
    assert_eq!(result["reason"], "quota_hold");
    assert_eq!(after.dispatch_claimed_at, None);
    assert_eq!(after.dispatch_attempt, attempt);
    assert_eq!(
        (after.state.as_str(), after.delivery_state.as_str()),
        ("queued", "held")
    );
    assert_eq!(exact_pending(f, input).await, 0);
    assert_eq!(slot(f).await, ("free".into(), None, None));
}

async fn proof(f: &Fixture, input: &InputStatus) -> (i32, i32) {
    sqlx::query_as(
        "select c.proven_unsent_through,i.quota_wake_no_transmit_through
         from inputs i join commands c on c.id=i.command_id where i.id=$1",
    )
    .bind(input.id)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn held_local_block_then_control(pool: PgPool, stop_execution: bool) {
    let f = Fixture::new(pool).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;
    assert_dispatched(&f, &input).await;
    let at = wake.due + TimeDelta::seconds(1);
    reserve(&f, 960, at, at + TimeDelta::days(2)).await;
    block_before_claim(&f, &input, 1).await;
    assert_eq!(proof(&f, &input).await, (1, 1));
    let owner = f.input("independent-queued-input").await;
    assert_eq!(queued_ids(&f).await, vec![input.id, owner.input_id]);

    if stop_execution {
        stop(&f).await;
    } else {
        assert!(interrupt(&f).await.is_none());
    }
    let after = input_status(&f, input.id).await;
    let visible = queued_ids(&f).await;
    assert_eq!(exact_pending(&f, &input).await, 0);
    assert_eq!(slot(&f).await, ("free".into(), None, None));
    assert!(
        after.state == "cancelled"
            && after.delivery_state == "completed"
            && visible == vec![owner.input_id],
        "revoked local-block wake stayed visible: {after:?}; queued={visible:?}",
    );
}

#[tokio::test]
async fn locally_blocked_wake_disappears_from_snapshot_after_interrupt() {
    let pool = canterlot_hub::testkit::db().await;
    held_local_block_then_control(pool, false).await;
}

#[tokio::test]
async fn locally_blocked_wake_disappears_from_snapshot_after_stop() {
    let pool = canterlot_hub::testkit::db().await;
    held_local_block_then_control(pool, true).await;
}

#[tokio::test]
async fn withdrawn_then_locally_blocked_wake_does_not_strand_third_attempt() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let execution = live(&f).await;
    let wake = arm_wake(&f, execution).await;
    let input = fire_wake(&f, &wake).await;
    assert_dispatched(&f, &input).await;
    let first = claim(&f, &input).await.expect("first wake claim");
    assert!(first.newly_claimed);
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(send(&f, &first, &tx).await, HandOff::Sent);
    let sent = frame(rx.try_recv().unwrap());
    assert_eq!(sent.command_id, input.command_id.to_string());
    assert_eq!(sent.dispatch_attempt, 1);

    let at = wake.due + TimeDelta::seconds(1);
    let reset = at + TimeDelta::days(2);
    reserve(&f, 960, at, reset).await;
    let first_withdraw = exact_withdrawal(&f, &input, 1).await;
    withdraw(&f, &credential, &input, first_withdraw, 1, &tx, &mut rx).await;
    assert_eq!(proof(&f, &input).await, (0, 1));

    let next_reset = reset + TimeDelta::days(1);
    reserve(&f, 100, at + TimeDelta::seconds(2), next_reset).await;
    for attempt in [2, 3] {
        let next = dispatch(&f).await;
        assert!(
            matches!(next, DispatchOutcome::Dispatched { input_id, command_id, attempt: a, execution_id, .. }
                if input_id == input.id && command_id == input.command_id && a == attempt && execution_id == execution),
            "{next:?}",
        );
        if attempt == 2 {
            reserve(&f, 960, at + TimeDelta::seconds(4), next_reset).await;
            block_before_claim(&f, &input, 2).await;
            assert_eq!(proof(&f, &input).await, (0, 2));
            reserve(
                &f,
                100,
                at + TimeDelta::seconds(6),
                next_reset + TimeDelta::days(1),
            )
            .await;
        }
    }

    assert_eq!(input_status(&f, input.id).await.dispatch_claimed_at, None);
    if let Some(id) = interrupt(&f).await {
        withdraw(&f, &credential, &input, id, 3, &tx, &mut rx).await;
    }
    let after = input_status(&f, input.id).await;
    let exact_slot = slot(&f).await;
    let prefixes = proof(&f, &input).await;
    assert_eq!(exact_pending(&f, &input).await, 0);
    assert!(claim(&f, &input).await.is_none());
    let owner = f.input("independent-after-mixed-proof").await;
    let next = dispatch(&f).await;
    assert!(
        after.state == "cancelled"
            && after.delivery_state == "completed"
            && exact_slot == ("free".into(), None, None)
            && matches!(next, DispatchOutcome::Dispatched { input_id, .. } if input_id == owner.input_id),
        "revoked mixed-proof wake stranded third attempt: {after:?}; slot={exact_slot:?}; proof={prefixes:?}; next={next:?}",
    );
    assert_eq!(prefixes, (0, 2));
}

#[tokio::test]
async fn same_attempt_reclaim_preserves_possible_transmission_after_interrupt() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let (input, first) = claimed_wake(&f).await;
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(ControlDown { msg: None }).unwrap();
    assert_eq!(send(&f, &first, &tx).await, HandOff::Full);
    assert!(rx.try_recv().unwrap().msg.is_none());
    assert_eq!(proof(&f, &input).await, (1, 0));
    let replay = claim(&f, &input).await.expect("same-attempt reclaim");
    assert!(replay.newly_claimed);
    assert_eq!(replay.row.dispatch_attempt, 1);
    assert_eq!(proof(&f, &input).await, (0, 0));
    assert_eq!(send(&f, &replay, &tx).await, HandOff::Sent);
    let sent = frame(rx.try_recv().unwrap());
    let before = input_status(&f, input.id).await;
    let withdraw_id = interrupt(&f)
        .await
        .expect("potentially issued wake needs withdrawal");
    let after = input_status(&f, input.id).await;
    assert_eq!(after.state, "dispatched");
    assert_eq!(after.delivery_state, "pending");
    assert_eq!(after.dispatch_claimed_at, before.dispatch_claimed_at);
    assert_eq!(proof(&f, &input).await, (0, 0));

    let attempt = sent.dispatch_attempt;
    apply_worker_facts(
        &f,
        &credential,
        sent,
        vec![Body::InputAccepted(InputAccepted {
            command_id: input.command_id.to_string(),
            dispatch_attempt: attempt,
            machine_time_ms: 100,
            fork_cut: None,
        })],
    )
    .await;
    assert_eq!(input_status(&f, input.id).await.state, "accepted");
    assert_eq!(proof(&f, &input).await, (0, 0));
    assert!(command_claim(&f, withdraw_id).await.is_none());
}
