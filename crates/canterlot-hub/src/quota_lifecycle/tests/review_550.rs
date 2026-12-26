use super::*;

async fn cost(pool: &PgPool, owner: Uuid, k: i16, revision: i64) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    crate::go_policy::save_turn_cost_in_tx(&mut tx, owner, k, revision, Utc::now()).await?;
    tx.commit().await?;
    Ok(())
}

async fn linked(stop: bool, retry: bool, conflict: Option<&str>) -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_turn_for_wake(&pool).await?;
    let old_reset = Utc::now() - Duration::seconds(60);
    let job = named_limit_for_wake(&pool, &turn, old_reset, false).await?;
    let wake = RealRefusedWake {
        turn,
        job,
        old_reset,
    };
    let turn = &wake.turn;
    let (_lease, context) = fire_auto(&pool, &wake).await?;
    let (input, command): (Uuid, Uuid) = sqlx::query_as(
        "select id, command_id from inputs where quota_wake_job_id=$1 and state='queued'",
    )
    .bind(wake.job.id)
    .fetch_one(&pool)
    .await?;
    let mut tx = crate::db::begin(&pool).await?;
    let (choice, policy) =
        go_named::continuation_choice_in_tx(&mut tx, turn.owner, turn.conversation, &context)
            .await?;
    let steer = go_named::steer_input_in_tx(
        &mut tx,
        turn.owner,
        turn.conversation,
        input,
        &choice,
        Uuid::now_v7(),
        Utc::now(),
        &context.clone().with_turn(policy),
    )
    .await?;
    tx.commit().await?;
    sqlx::query("update commands set created_at='2000-01-01 UTC' where id=$1")
        .bind(steer)
        .execute(&pool)
        .await?;
    assert_eq!(
        crate::delivery::receipts::expire_steers(
            &pool,
            crate::config::HubTimers::default().steer_outcome
        )
        .await?,
        1
    );
    let expired:bool=sqlx::query_scalar("select dispatch_claimed_at is null and delivery_state='completed' and last_status='dispatch_deferred' and result->>'reason'='steer_expired' from commands where id=$1").bind(steer).fetch_one(&pool).await?;
    assert!(expired);
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![(1, real_opened(turn)), (2, real_finished(turn))])
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let result = ClaimedWake::dispatch(&pool, turn.conversation, &context).await?;
    assert!(
        matches!(result,DispatchOutcome::Dispatched{attempt:1,command_id,..} if command_id==command),
        "{result:?}"
    );
    if let Some(column) = conflict {
        sqlx::query("update commands set dispatch_claimed_at=case when $2='claim' then now() end,
            stored_at=case when $2='stored' then now() end,
            payload=case when $2='wrong_input' then payload||jsonb_build_object('input_id',$3::uuid) else payload end
            where id=$1").bind(steer).bind(column).bind(Uuid::now_v7()).execute(&pool).await?;
    }
    cost(&pool, turn.owner, 100, 0).await?;
    assert!(claim_named(&pool, command, &context).await?.is_none());
    let refused = wake_state(&pool, input).await?;
    assert_eq!(refused.input_state, "queued");
    assert_eq!(refused.proven_unsent_through, 1);
    cost(&pool, turn.owner, 0, 1).await?;
    if retry {
        let result = ClaimedWake::dispatch(&pool, turn.conversation, &context).await?;
        assert!(
            matches!(result,DispatchOutcome::Dispatched{attempt:2,command_id,..} if command_id==command),
            "{result:?}"
        );
    }
    let pair = crate::quota_identity::QuotaPair::new(GO_SUBSCRIPTION, "go-primary").unwrap();
    let before =
        quota_turns::turn_workload_in_tx(&mut *pool.acquire().await?, turn.owner, &pair).await?;
    if stop {
        control::request_stop_execution(
            &pool,
            turn.owner,
            turn.conversation,
            false,
            "linked-stop",
            Uuid::now_v7(),
        )
        .await?;
    } else {
        control::request_stop(
            &pool,
            turn.owner,
            turn.conversation,
            "linked-interrupt",
            Uuid::now_v7(),
        )
        .await?;
    }
    let after = wake_state(&pool, input).await?;
    let proof:i32=sqlx::query_scalar("select quota_wake_no_transmit_through from inputs where id=$1 and quota_wake_revoked_at is not null").bind(input).fetch_one(&pool).await?;
    let remaining =
        quota_turns::turn_workload_in_tx(&mut *pool.acquire().await?, turn.owner, &pair).await?;
    let slot: String =
        sqlx::query_scalar("select run_slot from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    if conflict.is_some() {
        assert_eq!(after.turn_state, "assigned");
        assert_eq!(remaining, before);
        assert_eq!(proof, 0);
        return Ok(());
    }
    assert_eq!(
        (
            &*after.input_state,
            &*after.command_state,
            &*after.turn_state,
            &*slot,
            proof
        ),
        ("cancelled", "completed", "cancelled", "free", 1),
        "{after:?}"
    );
    assert_eq!(remaining.active_paid + 1, before.active_paid);
    assert_eq!(
        remaining.awaiting_reflection_paid,
        before.awaiting_reflection_paid
    );
    if stop {
        control::continue_queue(
            &pool,
            turn.owner,
            turn.conversation,
            "linked-continue",
            Uuid::now_v7(),
        )
        .await?;
    }
    let owner = owner_after_wake(&pool, turn, &context).await?;
    let next = ClaimedWake::dispatch(&pool, turn.conversation, &context).await?;
    assert!(
        matches!(next,DispatchOutcome::Dispatched{input_id,..} if input_id==owner),
        "{next:?}"
    );
    Ok(())
}

#[tokio::test]
async fn expired_steer_held_interrupt() -> TestResult {
    linked(false, false, None).await
}
#[tokio::test]
async fn expired_steer_held_stop() -> TestResult {
    linked(true, false, None).await
}
#[tokio::test]
async fn expired_steer_retry_interrupt() -> TestResult {
    linked(false, true, None).await
}
#[tokio::test]
async fn expired_steer_retry_stop() -> TestResult {
    linked(true, true, None).await
}
#[tokio::test]
async fn conflicting_steer_preserves_reservation() -> TestResult {
    for reason in ["claim", "stored", "wrong_input"] {
        linked(false, false, Some(reason)).await?;
    }
    Ok(())
}

async fn archive_after_withdrawal(ordinary: bool, conflict: bool) -> TestResult {
    let pool = crate::testkit::db().await;
    let mut wake = auto_wake(&pool).await?;
    let turn = &wake.wake.turn;
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(ControlDown { msg: None })?;
    assert_eq!(wake.send(&pool, &tx).await, HandOff::Full);
    rx.try_recv()?;
    if ordinary {
        control::request_stop(
            &pool,
            turn.owner,
            turn.conversation,
            "replace-auto",
            Uuid::now_v7(),
        )
        .await?;
        let owner = submit_owner(&pool, &wake).await?;
        let DispatchOutcome::Dispatched {
            command_id,
            input_id,
            attempt: 1,
            ..
        } = ClaimedWake::dispatch(&pool, turn.conversation, &wake.context).await?
        else {
            panic!("owner dispatch")
        };
        assert_eq!(input_id, owner);
        let ordinary_auto:bool=sqlx::query_scalar("select i.quota_wake_job_id is null and p.intent='auto' from inputs i join go_command_policies p on p.command_id=i.command_id where i.id=$1").bind(owner).fetch_one(&pool).await?;
        assert!(ordinary_auto);
        wake.input_id = owner;
        wake.first = claim_named(&pool, command_id, &wake.context)
            .await?
            .expect("owner claim");
    } else {
        cost(&pool, turn.owner, 100, 0).await?;
        assert!(
            claim_named(&pool, wake.first.row.id, &wake.context)
                .await?
                .is_none()
        );
        assert_eq!(
            wake_state(&pool, wake.input_id).await?.input_state,
            "queued"
        );
        cost(&pool, turn.owner, 0, 1).await?;
        assert!(matches!(
            ClaimedWake::dispatch(&pool, turn.conversation, &wake.context).await?,
            DispatchOutcome::Dispatched { attempt: 2, .. }
        ));
        wake.first = claim_named(&pool, wake.first.row.id, &wake.context)
            .await?
            .expect("wake retry");
    }
    let command = wake.first.row.id;
    let attempt = if ordinary { 1 } else { 2 };
    assert_eq!(wake.send(&pool, &tx).await, HandOff::Sent);
    let Some(control_down::Msg::Command(frame)) = rx.try_recv()?.msg else {
        panic!("base frame")
    };
    assert_eq!(frame.dispatch_attempt, attempt);
    assert_eq!(frame.command_id, command.to_string());
    let reset = Utc::now() + Duration::days(3);
    let entered = observe_weekly(&pool, &wake, 96, reset).await?;
    assert!(entered.withdrawn.contains(&turn.conversation));
    let id=sqlx::query_scalar("select id from commands where kind='withdraw_input' and target_command_id=$1 and delivery_state='pending'").bind(command).fetch_one(&pool).await?;
    withdraw(&pool, &wake, id, attempt, &tx, &mut rx).await?;
    let withdrawn = wake_state(&pool, wake.input_id).await?;
    assert_eq!(withdrawn.input_state, "queued");
    assert_eq!(withdrawn.turn_state, "assigned");
    assert!(withdrawn.dispatch_claimed_at.is_some());
    if ordinary {
        let left = observe_weekly(&pool, &wake, 10, reset + Duration::days(1)).await?;
        assert!(left.left.contains(&turn.conversation));
        assert!(matches!(
            ClaimedWake::dispatch(&pool, turn.conversation, &wake.context).await?,
            DispatchOutcome::Dispatched { attempt: 2, .. }
        ));
        cost(&pool, turn.owner, 100, 0).await?;
        assert!(claim_named(&pool, command, &wake.context).await?.is_none());
        let local = wake_state(&pool, wake.input_id).await?;
        assert_eq!(
            (&*local.input_state, local.proven_unsent_through),
            ("queued", 0)
        );
    }
    let proof: i32 =
        sqlx::query_scalar("select quota_wake_no_transmit_through from inputs where id=$1")
            .bind(wake.input_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(proof, if ordinary { 0 } else { 2 });
    if conflict {
        sqlx::query("update commands set result=jsonb_build_object('refused',true) where id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
    }
    use crate::model::ExecutionState;
    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Stopped, Some("user_stop")),
    ] {
        crate::executions::set_state(&pool, turn.execution, state, outcome, Uuid::now_v7()).await?;
    }
    crate::deletion::trash(
        &pool,
        turn.owner,
        turn.conversation,
        "withdrawn-trash",
        Uuid::now_v7(),
    )
    .await?;
    let dir = crate::testkit::scratch_dir()?;
    let (_config, store) = crate::testkit::test_blob_store(dir.path());
    for _ in 0..2 {
        crate::deletion::purge(
            &pool,
            store.as_ref(),
            turn.owner,
            turn.conversation,
            DateTime::<Utc>::MAX_UTC,
            "withdrawn-purge",
            Uuid::now_v7(),
        )
        .await?;
        let anonymous:i64=sqlx::query_scalar("select coalesce(sum(unresolved_paid),0)::bigint from go_purged_paid_workload where owner_id=$1").bind(turn.owner).fetch_one(&pool).await?;
        assert_eq!(
            anonymous,
            i64::from(conflict),
            "anonymous workload after verified withdrawal"
        );
    }
    Ok(())
}

#[tokio::test]
async fn wake_refusal_then_withdrawal_purge() -> TestResult {
    archive_after_withdrawal(false, false).await
}
#[tokio::test]
async fn owner_withdrawal_then_refusal_purge() -> TestResult {
    archive_after_withdrawal(true, false).await
}
#[tokio::test]
async fn conflicting_control_keeps_charge() -> TestResult {
    for ordinary in [false, true] {
        archive_after_withdrawal(ordinary, true).await?;
    }
    Ok(())
}
