use super::*;
use canterlot_hub::delivery::control::CancelOutcome;
use canterlot_proto::worker::v1::{InputAccepted, InputTransmissionStarted};

async fn command_claim(f: &Fixture, id: Uuid) -> Option<Claim> {
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    outbox::claim_for_send(&f.pool, &row).await.unwrap()
}

async fn exact_withdrawal(f: &Fixture, input: &InputStatus, attempt: u32) -> Uuid {
    sqlx::query_scalar(
        "select id from commands where kind='withdraw_input' and target_command_id=$1
           and payload->>'target_dispatch_attempt'=$2::text and delivery_state='pending'",
    )
    .bind(input.command_id)
    .bind(attempt.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn apply_worker_facts(f: &Fixture, credential: &[u8], frame: Command, facts: Vec<Body>) {
    let expected = 1 + facts.len() as u64;
    let journal = wake_journal(frame, facts);
    assert_eq!(
        Ingest::new(f.pool.clone())
            .apply_batch(f.seed.machine_id, credential, JournalKind::Sj, &journal)
            .await
            .unwrap(),
        IngestOutcome::Committed {
            up_to_seq: expected
        },
    );
}

async fn withdraw(
    f: &Fixture,
    credential: &[u8],
    input: &InputStatus,
    id: Uuid,
    attempt: u32,
    tx: &mpsc::Sender<ControlDown>,
    rx: &mut mpsc::Receiver<ControlDown>,
) {
    let claim = command_claim(f, id).await.expect("exact protective claim");
    assert_eq!(send(f, &claim, tx).await, HandOff::Sent);
    let frame = frame(rx.try_recv().unwrap());
    assert_eq!(frame.command_id, id.to_string());
    let Some(command::Kind::WithdrawInput(withdraw)) = &frame.kind else {
        panic!("withdrawal frame expected");
    };
    assert_eq!(withdraw.target_command_id, input.command_id.to_string());
    assert_eq!(withdraw.target_dispatch_attempt, attempt);
    apply_worker_facts(
        f,
        credential,
        frame,
        vec![Body::InputWithdrawn(InputWithdrawn {
            command_id: input.command_id.to_string(),
            dispatch_attempt: attempt,
        })],
    )
    .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SecondHandoff {
    Unclaimed,
    Full,
    Sent,
}

async fn retry_wake_revocation(pool: PgPool, handoff: SecondHandoff) {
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
    assert_eq!(
        frame(rx.try_recv().unwrap()).command_id,
        input.command_id.to_string()
    );

    let high_at = wake.due + TimeDelta::seconds(1);
    let reset = high_at + TimeDelta::days(2);
    observe(&f, "claude", Window::Weekly, 960, Some(reset), high_at).await;
    tick(&f.pool, high_at).await;
    let first_withdraw = exact_withdrawal(&f, &input, 1).await;
    withdraw(&f, &credential, &input, first_withdraw, 1, &tx, &mut rx).await;
    let queued = input_status(&f, input.id).await;
    assert_eq!(
        (queued.state.as_str(), queued.delivery_state.as_str()),
        ("queued", "held")
    );

    let low_at = high_at + TimeDelta::seconds(2);
    observe(
        &f,
        "claude",
        Window::Weekly,
        100,
        Some(reset + TimeDelta::days(1)),
        low_at,
    )
    .await;
    tick(&f.pool, low_at).await;
    let second = dispatch(&f).await;
    assert!(
        matches!(second, DispatchOutcome::Dispatched { input_id, command_id, attempt: 2, execution_id, .. }
        if input_id == input.id && command_id == input.command_id && execution_id == execution),
        "{second:?}"
    );
    if handoff != SecondHandoff::Unclaimed {
        let fresh = claim(&f, &input).await.expect("fresh second claim");
        assert!(fresh.newly_claimed);
        if handoff == SecondHandoff::Full {
            tx.try_send(ControlDown { msg: None }).unwrap();
            assert_eq!(send(&f, &fresh, &tx).await, HandOff::Full);
            assert!(rx.try_recv().unwrap().msg.is_none());
        } else {
            assert_eq!(send(&f, &fresh, &tx).await, HandOff::Sent);
            let sent = frame(rx.try_recv().unwrap());
            assert_eq!(sent.command_id, input.command_id.to_string());
            assert_eq!(sent.dispatch_attempt, 2);
        }
    }
    let before = input_status(&f, input.id).await;
    assert_eq!(
        before.dispatch_claimed_at.is_some(),
        handoff == SecondHandoff::Sent
    );
    let withdrawal = interrupt(&f).await;
    if handoff == SecondHandoff::Sent {
        assert!(withdrawal.is_some());
    }
    if let Some(id) = withdrawal {
        withdraw(&f, &credential, &input, id, 2, &tx, &mut rx).await;
    }
    let after = input_status(&f, input.id).await;
    let slot: (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (revoked, prefix, worker_proof): (bool, i32, i32) = sqlx::query_as(
        "select i.quota_wake_revoked_at is not null,c.proven_unsent_through,i.quota_wake_no_transmit_through
         from inputs i join commands c on c.id=i.command_id where i.id=$1",
    )
    .bind(input.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(revoked);
    assert_eq!(prefix, 0, "worker withdrawal did not prove local non-send");
    assert_eq!(
        worker_proof,
        if handoff == SecondHandoff::Sent { 2 } else { 1 },
        "worker proof covers only attempts with an exact withdrawal",
    );
    assert!(claim(&f, &input).await.is_none());
    let owner = f.input("next-owner-input").await;
    let next = dispatch(&f).await;
    assert!(
        after.state == "cancelled"
            && after.delivery_state == "completed"
            && slot == ("free".into(), None, None)
            && matches!(next, DispatchOutcome::Dispatched { input_id, .. } if input_id == owner.input_id),
        "revoked second attempt stranded ordinary delivery: {after:?}; slot={slot:?}; next={next:?}",
    );
}

#[tokio::test]
async fn withdrawn_wake_second_unclaimed_attempt_does_not_strand_ordinary_slot() {
    let pool = canterlot_hub::testkit::db().await;
    retry_wake_revocation(pool, SecondHandoff::Unclaimed).await;
}

#[tokio::test]
async fn withdrawn_wake_second_full_attempt_does_not_strand_ordinary_slot() {
    let pool = canterlot_hub::testkit::db().await;
    retry_wake_revocation(pool, SecondHandoff::Full).await;
}

#[tokio::test]
async fn withdrawn_wake_sent_again_settles_with_matching_ordinary_receipt() {
    let pool = canterlot_hub::testkit::db().await;
    retry_wake_revocation(pool, SecondHandoff::Sent).await;
}

async fn late_acceptance_retires_control(pool: PgPool, cancel_already_claimed: bool) {
    let f = Fixture::new(pool).await;
    let credential = synthetic_credential(&f).await;
    let (input, first) = claimed_wake(&f).await;
    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(send(&f, &first, &tx).await, HandOff::Sent);
    let sent = frame(rx.try_recv().unwrap());
    let withdraw = interrupt(&f)
        .await
        .expect("exact withdrawal before transmission");
    let (control, claimed) = if cancel_already_claimed {
        let outcome = f
            .client
            .send(
                Method::POST,
                &format!("/api/v1/inputs/{}/cancel", input.id),
                Some("cancel-claimed-wake"),
                None,
            )
            .await;
        assert_eq!(outcome.status, 200);
        let CancelOutcome::CancelRequested { cancel_command_id } = outcome.json() else {
            panic!("expected an exact cancel command");
        };
        (
            cancel_command_id,
            Some(
                command_claim(&f, cancel_command_id)
                    .await
                    .expect("claimed cancellation"),
            ),
        )
    } else {
        (withdraw, None)
    };
    let id = sent.command_id.clone();
    let attempt = sent.dispatch_attempt;
    apply_worker_facts(
        &f,
        &credential,
        sent,
        vec![
            Body::TransmissionStarted(InputTransmissionStarted {
                command_id: id.clone(),
                dispatch_attempt: attempt,
                machine_time_ms: 100,
            }),
            Body::InputAccepted(InputAccepted {
                command_id: id,
                dispatch_attempt: attempt,
                machine_time_ms: 200,
                fork_cut: None,
            }),
        ],
    )
    .await;
    let accepted = input_status(&f, input.id).await;
    assert_eq!(accepted.state, "accepted");
    assert_eq!(accepted.delivery_state, "completed");
    if let Some(claimed) = &claimed {
        assert_ne!(send(&f, claimed, &tx).await, HandOff::Sent);
        assert!(rx.try_recv().is_err());
    }
    let states: Vec<(Uuid, String)> =
        sqlx::query_as("select id,delivery_state from commands where id=any($1) order by id")
            .bind(vec![control, withdraw])
            .fetch_all(&f.pool)
            .await
            .unwrap();
    let repeated = command_claim(&f, control).await;
    assert!(
        states.iter().all(|(_, state)| state == "completed") && repeated.is_none(),
        "accepted wake left obsolete ordinary controls pending: {states:?}; reclaimed={}",
        repeated.is_some(),
    );
    assert!(claim(&f, &input).await.is_none());

    let timers = HubTimers::default();
    let registry = Registry::new(timers.clone());
    let mut lease = registry.connect_for_tests_with_credential(
        f.seed.machine_id,
        &["pilot_v1".into()],
        credential,
    );
    let (shutdown, signal) = watch::channel(false);
    let runner = tokio::spawn(outbox::run(f.pool.clone(), registry, timers, signal));
    let message = tokio::time::timeout(Duration::from_secs(10), lease.commands().recv()).await;
    shutdown.send(true).unwrap();
    runner.await.unwrap();
    let first = frame(
        message
            .expect("outbox must send the independent interrupt")
            .unwrap(),
    );
    assert!(matches!(first.kind, Some(command::Kind::Interrupt(_))));
}

#[tokio::test]
async fn ordinary_wake_accepted_before_withdraw_claim_retires_control() {
    let pool = canterlot_hub::testkit::db().await;
    late_acceptance_retires_control(pool, false).await;
}

#[tokio::test]
async fn ordinary_wake_accepted_after_cancel_claim_retires_control() {
    let pool = canterlot_hub::testkit::db().await;
    late_acceptance_retires_control(pool, true).await;
}

#[path = "review_532.rs"]
mod review_532;
