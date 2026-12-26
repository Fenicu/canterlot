use super::*;
use canterlot_proto::worker::v1::{InputAccepted, InputTransmissionStarted, InputWithdrawn};

async fn claim_control(pool: &PgPool, id: Uuid) -> ValueResult<Option<Claim>> {
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(outbox::claim_for_send(pool, &row).await?)
}

async fn journal(
    pool: &PgPool,
    wake: &ClaimedWake,
    envelope: Command,
    facts: Vec<Body>,
) -> TestResult {
    let seed = crate::testkit::Seed {
        owner_id: wake.wake.turn.owner,
        machine_id: wake.wake.turn.machine,
        conversation_id: wake.wake.turn.conversation,
    };
    let expected = 1 + facts.len() as u64;
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: std::iter::once(Body::JournalOpened(JournalOpened {
            execution_id: envelope.execution_id,
            generation: envelope.execution_generation,
            supervisor_protocol_version: 1,
        }))
        .chain(facts)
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
        IngestOutcome::Committed {
            up_to_seq: expected
        },
    );
    Ok(())
}

async fn send_control(
    pool: &PgPool,
    claim: &Claim,
    tx: &mpsc::Sender<ControlDown>,
) -> ValueResult<HandOff> {
    Ok(outbox::hand_off(
        pool,
        &claim.row,
        outbox::to_proto(&claim.row)?,
        tx,
        claim.newly_claimed,
    )
    .await)
}

async fn withdraw(
    pool: &PgPool,
    wake: &ClaimedWake,
    id: Uuid,
    attempt: u32,
    tx: &mpsc::Sender<ControlDown>,
    rx: &mut mpsc::Receiver<ControlDown>,
) -> TestResult {
    let claim = claim_control(pool, id)
        .await?
        .expect("exact withdrawal claim");
    assert_eq!(send_control(pool, &claim, tx).await?, HandOff::Sent);
    let Some(control_down::Msg::Command(frame)) = rx.try_recv()?.msg else {
        panic!("missing protective command frame");
    };
    let Some(command::Kind::WithdrawInput(withdraw)) = &frame.kind else {
        panic!("wrong protective command frame");
    };
    assert_eq!(frame.command_id, id.to_string());
    assert_eq!(withdraw.target_command_id, wake.first.row.id.to_string());
    assert_eq!(withdraw.target_dispatch_attempt, attempt);
    journal(
        pool,
        wake,
        frame,
        vec![Body::InputWithdrawn(InputWithdrawn {
            command_id: wake.first.row.id.to_string(),
            dispatch_attempt: attempt,
        })],
    )
    .await
}

async fn observe_weekly(
    pool: &PgPool,
    wake: &ClaimedWake,
    percent: u32,
    reset: DateTime<Utc>,
) -> ValueResult<crate::crunch::WeeklyEffect> {
    let owner = wake.wake.turn.owner;
    let at = millis(Utc::now());
    let started = real_start_poll(
        pool,
        owner,
        wake.wake.turn.machine,
        "go-primary",
        at,
        wake.context.connection_id,
    )
    .await?;
    let fetched = millis(Utc::now());
    real_finish_poll(
        pool,
        owner,
        &started,
        Some((
            [10, percent, 20],
            [at + Duration::hours(4), reset, at + Duration::days(20)],
            fetched,
        )),
        Utc::now(),
    )
    .await?;
    let mut tx = crate::db::begin(pool).await?;
    let effect = crate::crunch::apply_weekly_rule_in_tx(
        &mut tx,
        wake.wake.turn.owner,
        GO_SUBSCRIPTION,
        "go-primary",
        &LimitsConfig::default(),
        at,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    Ok(effect)
}

async fn workload(pool: &PgPool, wake: &ClaimedWake) -> ValueResult<quota_turns::TurnWorkload> {
    let mut conn = pool.acquire().await?;
    let pair = crate::quota_identity::QuotaPair::new(GO_SUBSCRIPTION, "go-primary").unwrap();
    Ok(quota_turns::turn_workload_in_tx(&mut conn, wake.wake.turn.owner, &pair).await?)
}

async fn submit_owner(pool: &PgPool, wake: &ClaimedWake) -> ValueResult<Uuid> {
    owner_after_wake(pool, &wake.wake.turn, &wake.context).await
}
async fn owner_after_wake(
    pool: &PgPool,
    turn: &RealNamedDelivery,
    context: &go_named::NamedValidationContext,
) -> ValueResult<Uuid> {
    let mut tx = crate::db::begin(pool).await?;
    let (choice, policy) =
        go_named::continuation_choice_in_tx(&mut tx, turn.owner, turn.conversation, context)
            .await?;
    let now = Utc::now();
    let submitted = go_named::submit_input_in_tx(
        &mut tx,
        &crate::delivery::SubmitInput {
            owner_id: turn.owner,
            conversation_id: turn.conversation,
            idempotency_key: "owner-after-revoked-wake".into(),
            content: vec![ContentBlock::Text {
                text: "test".into(),
            }],
            received_at: now,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
        &choice,
        now,
        &context.clone().with_turn(policy),
    )
    .await?;
    tx.commit().await?;
    Ok(submitted.input_id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SecondHandoff {
    Unclaimed,
    Closed,
    Sent,
}

async fn retry_wake_revocation(pool: PgPool, handoff: SecondHandoff) -> TestResult {
    let wake = ClaimedWake::new(&pool)
        .await
        .map_err(|error| format!("initial named wake: {error}"))?;
    let original_workload = workload(&pool, &wake).await?;
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(wake.send(&pool, &tx).await, HandOff::Sent);
    wake.assert_frame(rx.try_recv()?);
    let reset = Utc::now() + Duration::days(3);
    let entered = observe_weekly(&pool, &wake, 96, reset)
        .await
        .map_err(|error| format!("enter reserve: {error}"))?;
    let turn = &wake.wake.turn;
    assert!(
        entered.withdrawn.contains(&turn.conversation),
        "{:?}",
        entered.withdrawn
    );
    let first_withdraw: Uuid = sqlx::query_scalar(
        "select id from commands where kind='withdraw_input' and target_command_id=$1
            and payload->>'target_dispatch_attempt'='1' and delivery_state='pending'",
    )
    .bind(wake.first.row.id)
    .fetch_one(&pool)
    .await
    .map_err(|error| format!("first reserve withdrawal missing: {error}"))?;
    withdraw(&pool, &wake, first_withdraw, 1, &tx, &mut rx).await?;
    let queued = wake_state(&pool, wake.input_id).await?;
    assert_eq!(
        (queued.input_state.as_str(), queued.command_state.as_str()),
        ("queued", "held")
    );
    assert_eq!(queued.turn_state, "assigned");
    assert_eq!(
        workload(&pool, &wake).await?.active_paid,
        original_workload.active_paid
    );

    let left = observe_weekly(&pool, &wake, 10, reset + Duration::days(1))
        .await
        .map_err(|error| format!("exit reserve: {error}"))?;
    assert!(left.left.contains(&turn.conversation), "{:?}", left.left);
    let second = ClaimedWake::dispatch(&pool, turn.conversation, &wake.context).await?;
    assert!(
        matches!(second, DispatchOutcome::Dispatched { input_id, command_id, attempt: 2, execution_id, .. }
        if input_id == wake.input_id && command_id == wake.first.row.id && execution_id == turn.execution),
        "{second:?}"
    );
    if handoff != SecondHandoff::Unclaimed {
        let fresh = claim_named(&pool, wake.first.row.id, &wake.context)
            .await?
            .expect("second claim");
        assert!(fresh.newly_claimed);
        if handoff == SecondHandoff::Closed {
            let (closed, receive) = mpsc::channel(1);
            drop(receive);
            assert_eq!(send_control(&pool, &fresh, &closed).await?, HandOff::Closed);
        } else {
            assert_eq!(send_control(&pool, &fresh, &tx).await?, HandOff::Sent);
            let Some(control_down::Msg::Command(sent)) = rx.try_recv()?.msg else {
                panic!("missing attempt two frame");
            };
            assert_eq!(sent.command_id, wake.first.row.id.to_string());
            assert_eq!(sent.dispatch_attempt, 2);
        }
    }
    let before_control = workload(&pool, &wake).await?;
    let before = wake_state(&pool, wake.input_id).await?;
    assert_eq!(
        before.dispatch_claimed_at.is_some(),
        handoff == SecondHandoff::Sent
    );
    let control::StopOutcome::Requested {
        withdraw_command_id,
        ..
    } = control::request_stop(
        &pool,
        turn.owner,
        turn.conversation,
        "interrupt-second-named-wake",
        Uuid::now_v7(),
    )
    .await?;
    if handoff == SecondHandoff::Sent {
        assert!(withdraw_command_id.is_some());
    }
    if let Some(id) = withdraw_command_id {
        withdraw(&pool, &wake, id, 2, &tx, &mut rx).await?;
    }
    let after = wake_state(&pool, wake.input_id).await?;
    let current_workload = workload(&pool, &wake).await?;
    let queue: crate::delivery::LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    let slot = queue.slot()?;
    assert_eq!(after.proven_unsent_through, 0);
    let worker_proof: i32 =
        sqlx::query_scalar("select quota_wake_no_transmit_through from inputs where id=$1")
            .bind(wake.input_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        worker_proof,
        if handoff == SecondHandoff::Sent { 2 } else { 1 }
    );

    assert!(
        claim_named(&pool, wake.first.row.id, &wake.context)
            .await?
            .is_none()
    );
    eprintln!("after exact attempt-two revocation: {after:?}; slot={slot:?}");
    let owner = submit_owner(&pool, &wake)
        .await
        .map_err(|error| format!("independent named owner input: {error}"))?;
    let next = ClaimedWake::dispatch(&pool, turn.conversation, &wake.context).await?;
    assert!(
        after.input_state == "cancelled"
            && after.command_state == "completed"
            && after.turn_state == "cancelled"
            && slot == RunSlot::Free
            && current_workload.active_paid + 1 == before_control.active_paid
            && current_workload.awaiting_reflection_paid == before_control.awaiting_reflection_paid
            && matches!(next, DispatchOutcome::Dispatched { input_id, .. } if input_id == owner),
        "revoked second attempt stranded named delivery: {after:?}; slot={slot:?}; next={next:?}; workload={before_control:?}->{current_workload:?}",
    );
    Ok(())
}

#[tokio::test]
async fn withdrawn_wake_second_unclaimed_attempt_does_not_strand_named_slot() -> TestResult {
    let pool = crate::testkit::db().await;
    retry_wake_revocation(pool, SecondHandoff::Unclaimed).await
}

#[tokio::test]
async fn withdrawn_wake_second_closed_attempt_does_not_strand_named_slot() -> TestResult {
    let pool = crate::testkit::db().await;
    retry_wake_revocation(pool, SecondHandoff::Closed).await
}

#[tokio::test]
async fn withdrawn_wake_sent_again_settles_with_matching_named_receipt() -> TestResult {
    let pool = crate::testkit::db().await;
    retry_wake_revocation(pool, SecondHandoff::Sent).await
}

#[tokio::test]
async fn named_wake_accepted_after_withdraw_claim_retires_control() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = ClaimedWake::new(&pool).await?;
    let original_workload = workload(&pool, &wake).await?;
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(wake.send(&pool, &tx).await, HandOff::Sent);
    let sent = wake.assert_frame(rx.try_recv()?);
    let id = wake.interrupt(&pool).await?;
    let claimed = claim_control(&pool, id).await?.expect("withdrawal claim");
    let delivered = sent.command_id.clone();
    journal(
        &pool,
        &wake,
        sent,
        vec![
            Body::TransmissionStarted(InputTransmissionStarted {
                command_id: delivered.clone(),
                dispatch_attempt: 1,
                machine_time_ms: 100,
            }),
            Body::InputAccepted(InputAccepted {
                command_id: delivered,
                dispatch_attempt: 1,
                machine_time_ms: 200,
                fork_cut: None,
            }),
        ],
    )
    .await?;
    assert_ne!(send_control(&pool, &claimed, &tx).await?, HandOff::Sent);
    assert!(rx.try_recv().is_err());
    let accepted = wake_state(&pool, wake.input_id).await?;
    assert_eq!(accepted.input_state, "accepted");
    assert_eq!(accepted.turn_state, "active");
    assert!(accepted.transmission_started_at.is_some());
    assert_eq!(workload(&pool, &wake).await?, original_workload);
    let state: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    let repeated = claim_control(&pool, id).await?;
    assert!(
        state == "completed" && repeated.is_none(),
        "accepted wake left obsolete named control pending: {state}; reclaimed={}",
        repeated.is_some(),
    );
    assert!(
        claim_named(&pool, wake.first.row.id, &wake.context)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn named_reclaimed_wake_keeps_charge_when_accepted_after_interrupt() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = ClaimedWake::new(&pool).await?;
    let before = workload(&pool, &wake).await?;
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(ControlDown { msg: None })?;
    assert_eq!(wake.send(&pool, &tx).await, HandOff::Full);
    assert!(rx.try_recv()?.msg.is_none());
    let released = wake_state(&pool, wake.input_id).await?;
    assert_eq!(released.proven_unsent_through, 1);
    assert_eq!(released.dispatch_claimed_at, None);

    let replay = claim_named(&pool, wake.first.row.id, &wake.context)
        .await?
        .expect("same-attempt named reclaim");
    assert!(replay.newly_claimed);
    assert_eq!(replay.row.dispatch_attempt, 1);
    assert_eq!(send_control(&pool, &replay, &tx).await?, HandOff::Sent);
    let sent = wake.assert_frame(rx.try_recv()?);
    let withdraw_id = wake.interrupt(&pool).await?;
    let after = wake_state(&pool, wake.input_id).await?;
    assert_eq!(after.turn_state, "assigned");
    assert_eq!(after.input_state, "dispatched");
    assert_eq!(after.command_state, "pending");
    assert!(after.dispatch_claimed_at.is_some());
    assert_eq!(workload(&pool, &wake).await?, before);

    let command_id = sent.command_id.clone();
    journal(
        &pool,
        &wake,
        sent,
        vec![Body::InputAccepted(InputAccepted {
            command_id,
            dispatch_attempt: 1,
            machine_time_ms: 100,
            fork_cut: None,
        })],
    )
    .await?;
    let accepted = wake_state(&pool, wake.input_id).await?;
    assert_eq!(accepted.input_state, "accepted");
    assert_eq!(accepted.turn_state, "active");
    let no_transmit: i32 =
        sqlx::query_scalar("select quota_wake_no_transmit_through from inputs where id=$1")
            .bind(wake.input_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(no_transmit, 0);

    assert_eq!(workload(&pool, &wake).await?, before);
    assert!(claim_control(&pool, withdraw_id).await?.is_none());
    Ok(())
}

async fn auto_wake(pool: &PgPool) -> ValueResult<ClaimedWake> {
    let wake = real_refused_wake(pool).await?;
    let (lease, context) = fire_auto(pool, &wake).await?;
    let result = ClaimedWake::dispatch(pool, wake.turn.conversation, &context).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        input_id,
        attempt: 1,
        ..
    } = result
    else {
        panic!("{result:?}")
    };
    let intent: String =
        sqlx::query_scalar("select intent from go_command_policies where command_id=$1")
            .bind(command_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(intent, "auto");
    let first = claim_named(pool, command_id, &context)
        .await?
        .expect("initial auto claim");
    Ok(ClaimedWake {
        wake,
        _lease: lease,
        context,
        input_id,
        first,
    })
}

async fn auto_wake_refusal(stop: bool, withdrawn: bool) -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = auto_wake(&pool).await?;
    let turn = &wake.wake.turn;
    let command = wake.first.row.id;
    let (tx, mut rx) = mpsc::channel(1);
    let attempt = if withdrawn {
        assert_eq!(wake.send(&pool, &tx).await, HandOff::Sent);
        wake.assert_frame(rx.try_recv()?);
        let reset = Utc::now() + Duration::days(3);
        let entered = observe_weekly(&pool, &wake, 96, reset).await?;
        assert!(entered.withdrawn.contains(&turn.conversation));
        let id=sqlx::query_scalar("select id from commands where kind='withdraw_input' and target_command_id=$1 and delivery_state='pending'").bind(command).fetch_one(&pool).await?;
        withdraw(&pool, &wake, id, 1, &tx, &mut rx).await?;
        let left = observe_weekly(&pool, &wake, 10, reset + Duration::days(1)).await?;
        assert!(left.left.contains(&turn.conversation));
        assert!(matches!(
            ClaimedWake::dispatch(&pool, turn.conversation, &wake.context).await?,
            DispatchOutcome::Dispatched { attempt: 2, .. }
        ));
        2
    } else {
        tx.try_send(ControlDown { msg: None })?;
        assert_eq!(wake.send(&pool, &tx).await, HandOff::Full);
        1
    };
    let mut conn = pool.acquire().await?;
    crate::go_policy::save_turn_cost_in_tx(&mut conn, turn.owner, 100, 0, Utc::now()).await?;
    drop(conn);
    assert!(
        claim_named(&pool, command, &wake.context).await?.is_none(),
        "nonpositive wake issued"
    );
    let refused = wake_state(&pool, wake.input_id).await?;
    assert_eq!(refused.input_state, "queued");
    assert_eq!(refused.turn_state, "assigned");
    assert_eq!(refused.proven_unsent_through, if withdrawn { 0 } else { 1 });
    let proof: i32 =
        sqlx::query_scalar("select quota_wake_no_transmit_through from inputs where id=$1")
            .bind(wake.input_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(proof, attempt);
    if withdrawn {
        let mut conn = pool.acquire().await?;
        crate::go_policy::save_turn_cost_in_tx(&mut conn, turn.owner, 0, 1, Utc::now()).await?;
        drop(conn);
        assert!(matches!(
            ClaimedWake::dispatch(&pool, turn.conversation, &wake.context).await?,
            DispatchOutcome::Dispatched { attempt: 3, .. }
        ));
    }
    if stop {
        control::request_stop_execution(
            &pool,
            turn.owner,
            turn.conversation,
            false,
            "stop-refused",
            Uuid::now_v7(),
        )
        .await?;
    } else {
        control::request_stop(
            &pool,
            turn.owner,
            turn.conversation,
            "interrupt-refused",
            Uuid::now_v7(),
        )
        .await?;
    }
    let retired = wake_state(&pool, wake.input_id).await?;
    assert_eq!(retired.input_state, "cancelled");
    assert_eq!(retired.turn_state, "cancelled");
    assert!(claim_named(&pool, command, &wake.context).await?.is_none());
    let slot: String =
        sqlx::query_scalar("select run_slot from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(slot, "free");
    Ok(())
}

#[tokio::test]
async fn auto_wake_full_refusal_then_revocation() -> TestResult {
    for stop in [false, true] {
        auto_wake_refusal(stop, false).await?;
    }
    Ok(())
}
#[tokio::test]
async fn auto_wake_withdrawal_refusal_then_revocation_before_next_claim() -> TestResult {
    for stop in [false, true] {
        auto_wake_refusal(stop, true).await?;
    }
    Ok(())
}

async fn fire_auto(
    pool: &PgPool,
    wake: &RealRefusedWake,
) -> ValueResult<(crate::session::TestLease, go_named::NamedValidationContext)> {
    // Исходный ход фикстуры явный. Продолжение должно унаследовать Авто.
    sqlx::query(
        "insert into go_account_permissions(owner_id,provider,account,auto_enabled)
        values ($1,'opencode','go-primary',true) on conflict(owner_id,provider,account)
        do update set auto_enabled=true",
    )
    .bind(wake.turn.owner)
    .execute(pool)
    .await?;
    sqlx::query("update go_command_policies set intent='auto' where command_id=$1")
        .bind(wake.turn.command)
        .execute(pool)
        .await?;
    fire_named_wake_with_policy(pool, wake).await
}

#[path = "review_550.rs"]
mod review_550;
