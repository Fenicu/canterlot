use super::*;
use crate::delivery::dispatch::dispatch_next_with_named_context;
use crate::quota_turns::history::historical_workload_in_tx;

const C: &str = "go-handoff";

struct Input {
    id: Uuid,
    command: Uuid,
    conversation: Uuid,
    execution: Uuid,
}

async fn admit(
    s: &Scenario,
    machine: Uuid,
    source: Source,
    conversation: Uuid,
    intent: AccountIntent,
) -> Result<Input, Box<dyn std::error::Error + Send + Sync>> {
    open_code_chat(&s.pool, conversation).await?;
    let choice = s.choice(machine, source).await?;
    let context = policy_context().with_turn(Some(NamedTurnContext::placement(
        s.owner,
        DELEGATE,
        NamedPolicyOrigin::NewChat,
        &intent,
        None,
    )?));
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    bind_chat_in_tx(&mut tx, s.owner, conversation, &choice, now, &context).await?;
    let started = start_execution_in_tx(
        &mut tx,
        s.owner,
        conversation,
        &choice,
        Uuid::now_v7(),
        now,
        &context,
    )
    .await?;
    tx.commit().await?;
    crate::executions::set_state(
        &s.pool,
        started.execution_id,
        ExecutionState::Starting,
        None,
        Uuid::now_v7(),
    )
    .await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    crate::executions::set_state_in_tx_with_start_receipt(
        &mut tx,
        started.execution_id,
        ExecutionState::Running,
        None,
        Uuid::now_v7(),
        machine,
    )
    .await?;
    let now = test_db_clock(&mut tx).await?;
    let input = submit_input_in_tx(
        &mut tx,
        &SubmitInput {
            owner_id: s.owner,
            conversation_id: conversation,
            idempotency_key: Uuid::now_v7().to_string(),
            content: text("synthetic handoff"),
            received_at: now,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
        &choice,
        now,
        &context,
    )
    .await?;
    tx.commit().await?;
    Ok(Input {
        id: input.input_id,
        command: input.command_id,
        conversation,
        execution: started.execution_id,
    })
}

async fn dispatch(s: &Scenario, input: &Input) -> Result<DispatchOutcome, sqlx::Error> {
    dispatch_next_with_named_context(
        &s.pool,
        input.conversation,
        gate(),
        Some(policy_context()),
        Uuid::now_v7(),
    )
    .await
}

async fn claim(s: &Scenario, row: &CommandRow) -> Result<Option<outbox::Claim>, sqlx::Error> {
    outbox::claim_for_send_for_named_context(
        &s.pool,
        row,
        &gate().session_capabilities,
        policy_context(),
    )
    .await
}

async fn fixture(
    historical: bool,
    auto: bool,
) -> Result<(Scenario, Source, Input), Box<dyn std::error::Error + Send + Sync>> {
    let (s, seed) = configured_pairs().await?;
    if historical {
        let a = admit(
            &s,
            s.primary,
            ORIGINAL,
            seed.conversation_id,
            explicit(ORIGINAL),
        )
        .await?;
        assert!(matches!(
            dispatch(&s, &a).await?,
            DispatchOutcome::Dispatched { .. }
        ));
        let row = command_row(&s.pool, a.command).await?;
        assert!(claim(&s, &row).await?.expect("A claim").newly_claimed);
        for receipt in [
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::AcceptanceUndetermined,
        ] {
            apply_input_receipt(&s.pool, a.command, 1, receipt, Uuid::now_v7()).await?;
        }
        assert_eq!(
            assignment_state(&s.pool, a.command).await?,
            Some(("uncertain".into(), None))
        );
    }
    s.report(s.primary, &[ORIGINAL.account], &[]).await?;
    let c = Source::fresh(C);
    s.report(s.other, &[INDEPENDENT], &[s.independent, c])
        .await?;
    s.poll(s.other, c, 84).await?;
    s.confirm(s.other, c.account).await?;
    s.enable(c.account).await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    go_usage::request_poll_in_tx(&mut tx, s.owner, c.account, now).await?;
    tx.commit().await?;
    s.poll(s.other, c, 84).await?;

    let conversation = testkit::seed_conversation(&s.pool, s.owner, s.other).await;
    let intent = if auto {
        AccountIntent::Auto
    } else {
        explicit(c)
    };
    let input = admit(&s, s.other, c, conversation, intent).await?;
    s.submit_probe(s.other, s.independent, DELEGATE, AccountIntent::Auto)
        .await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, c.account)?;
    let mut conn = s.pool.acquire().await?;
    let history = historical_workload_in_tx(&mut conn, s.owner, &pair).await?;
    assert_eq!(history.base.unobserved_paid(), 1);
    assert_eq!(history.additional.len(), usize::from(historical));
    if historical {
        let prior = &history.additional[0];
        assert_eq!(
            (
                &*prior.account,
                prior.live_paid,
                prior.unreflected_paid,
                prior.purged_paid
            ),
            (ORIGINAL.account, 1, 0, 0)
        );
    }
    let cost = crate::go_policy::load_turn_cost_in_tx(&mut conn, s.owner).await?;
    assert_eq!(cost.turn_cost, 5);
    drop(conn);
    Ok((s, c, input))
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct State {
    account: String,
    actor: String,
    intent: String,
    attempt: i32,
    delivery_state: String,
    claimed: bool,
    proven_unsent_through: i32,
    input_state: String,
    slot: String,
    slot_input: Option<Uuid>,
    slot_attempt: Option<i32>,
    assignment: String,
    transmitted: bool,
}

async fn state(s: &Scenario, input: &Input, auto: bool) -> Result<State, sqlx::Error> {
    let current: State = sqlx::query_as(
        "select b.account, p.actor, p.intent, c.dispatch_attempt as attempt,
                c.delivery_state, c.dispatch_claimed_at is not null as claimed,
                c.proven_unsent_through, i.state as input_state, q.run_slot as slot,
                q.run_slot_input_id as slot_input, q.run_slot_attempt as slot_attempt,
                a.state as assignment, a.transmission_started_at is not null as transmitted
           from commands c join go_command_bindings b on b.command_id=c.id
           join go_command_policies p on p.command_id=c.id
           join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=c.conversation_id
           join quota_turn_assignments a on a.turn_id=c.id and a.account=b.account
          where c.id=$1 and c.kind='go_input' and c.machine_id=$2 and i.id=$3",
    )
    .bind(input.command)
    .bind(s.other)
    .bind(input.id)
    .fetch_one(&s.pool)
    .await?;
    assert_eq!(
        (&*current.account, &*current.actor, &*current.intent),
        (C, "delegate", if auto { "auto" } else { "explicit" })
    );
    Ok(current)
}

fn assert_pending(current: &State, input: &Input, claimed: bool, unsent: i32) {
    assert_eq!(current.attempt, 1);
    assert_eq!(current.delivery_state, "pending");
    assert_eq!(current.input_state, "dispatched");
    assert_eq!(current.slot, "dispatching");
    assert_eq!(current.slot_input, Some(input.id));
    assert_eq!(current.slot_attempt, Some(1));
    assert_eq!(current.assignment, "assigned");
    assert!(!current.transmitted);
    assert_eq!(current.claimed, claimed);
    assert_eq!(current.proven_unsent_through, unsent);
}

fn assert_dispatch(outcome: &DispatchOutcome, s: &Scenario, input: &Input) {
    assert!(
        matches!(outcome,
        DispatchOutcome::Dispatched { command_id, input_id, machine_id, execution_id, attempt: 1, .. }
        if (*command_id, *input_id, *machine_id, *execution_id) ==
            (input.command, input.id, s.other, input.execution)),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn paid_auto_dispatch_rechecks_assigned_turn() -> TestResult {
    let mut observed = Vec::new();
    for used in [87, 85, 84] {
        let (s, c, input) = fixture(true, true).await?;
        s.poll(s.other, c, used).await?;
        let before = state(&s, &input, true).await?;
        assert_eq!(
            (
                &*before.delivery_state,
                before.attempt,
                &*before.input_state,
                &*before.slot,
                &*before.assignment
            ),
            ("held", 0, "queued", "free", "assigned")
        );
        assert!(!before.claimed && !before.transmitted);
        let outcome = dispatch(&s, &input).await?;
        let after = state(&s, &input, true).await?;
        if matches!(outcome, DispatchOutcome::Dispatched { .. }) {
            assert_dispatch(&outcome, &s, &input);
            assert_pending(&after, &input, false, 0);
        } else {
            assert_eq!(
                outcome,
                DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("score_not_positive")])
            );
            assert_eq!(after, before);
        }
        observed.push((95 - used, outcome, after));
    }
    assert!(
        observed[..2]
            .iter()
            .all(|(_, outcome, _)| matches!(outcome, DispatchOutcome::Blocked(_))),
        "negative and zero forecast issued: {observed:?}"
    );
    assert!(matches!(observed[2].1, DispatchOutcome::Dispatched { .. }));
    Ok(())
}

#[tokio::test]
async fn paid_auto_claim_rechecks_first_issue() -> TestResult {
    let mut observed = Vec::new();
    for used in [87, 85, 84] {
        let (s, c, input) = fixture(true, true).await?;
        assert_dispatch(&dispatch(&s, &input).await?, &s, &input);
        let row = command_row(&s.pool, input.command).await?;
        s.poll(s.other, c, used).await?;
        assert_pending(&state(&s, &input, true).await?, &input, false, 0);
        let claimed = claim(&s, &row).await?;
        let after = state(&s, &input, true).await?;
        if let Some(claimed) = &claimed {
            assert!(claimed.newly_claimed);
            assert_eq!(
                (claimed.row.id, &claimed.row.payload),
                (row.id, &row.payload)
            );
            assert_pending(&after, &input, true, 0);
        } else {
            assert!(!after.claimed && !after.transmitted);
            assert_ne!(after.slot, "dispatching", "refusal stranded the slot");
        }
        observed.push((95 - used, claimed.is_some(), after));
    }
    assert!(
        !observed[0].1 && !observed[1].1 && observed[2].1,
        "expected claim only at positive forecast: {observed:?}"
    );
    Ok(())
}

async fn transport(s: &Scenario, claimed: &outbox::Claim, closed: bool) -> TestResult {
    let (registry, _session) = registry_with(s.other, &["pilot_v1", "go_execution_v1"]);
    let command = outbox::to_proto_for_session(&claimed.row, &registry)?;
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let receiver = if closed {
        drop(receiver);
        None
    } else {
        Some(receiver)
    };
    let result = outbox::hand_off(
        &s.pool,
        &claimed.row,
        command,
        &sender,
        claimed.newly_claimed,
    )
    .await;
    assert_eq!(
        result,
        if closed {
            outbox::HandOff::Closed
        } else {
            outbox::HandOff::Sent
        }
    );
    drop(receiver);
    Ok(())
}

#[tokio::test]
async fn paid_auto_claim_rechecks_proven_unsent_reissue() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    assert_dispatch(&dispatch(&s, &input).await?, &s, &input);
    let row = command_row(&s.pool, input.command).await?;
    let first = claim(&s, &row).await?.expect("first claim at +1");
    assert!(first.newly_claimed);
    assert_pending(&state(&s, &input, true).await?, &input, true, 0);
    transport(&s, &first, true).await?;
    assert_pending(&state(&s, &input, true).await?, &input, false, 1);
    s.poll(s.other, c, 87).await?;
    let reissued = claim(&s, &row).await?;
    let after = state(&s, &input, true).await?;
    assert!(
        reissued.is_none(),
        "proven-unsent attempt reclaimed at -2: {after:?}"
    );
    assert!(!after.claimed && !after.transmitted);
    assert_ne!(after.slot, "dispatching", "refusal stranded the slot");
    Ok(())
}

#[tokio::test]
async fn paid_auto_claim_preserves_possible_transmission_replay() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    assert_dispatch(&dispatch(&s, &input).await?, &s, &input);
    let row = command_row(&s.pool, input.command).await?;
    let first = claim(&s, &row).await?.expect("first claim at +1");
    assert!(first.newly_claimed);
    transport(&s, &first, false).await?;
    s.poll(s.other, c, 87).await?;
    let before = state(&s, &input, true).await?;
    assert_pending(&before, &input, true, 0);
    let replay = claim(&s, &row)
        .await?
        .expect("possible transmission replay at -2");
    assert!(!replay.newly_claimed);
    assert_eq!(
        (
            replay.row.id,
            replay.row.dispatch_attempt,
            replay.row.execution_id,
            replay.row.execution_generation,
            &replay.row.payload
        ),
        (
            first.row.id,
            first.row.dispatch_attempt,
            first.row.execution_id,
            first.row.execution_generation,
            &first.row.payload
        )
    );
    assert_eq!(state(&s, &input, true).await?, before);
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(&s.pool, input.command, 1, receipt, Uuid::now_v7()).await?;
    }
    assert_eq!(
        assignment_state(&s.pool, input.command).await?,
        Some(("uncertain".into(), None))
    );
    apply_input_receipt(
        &s.pool,
        input.command,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    apply_run_finished(&s.pool, input.execution, input.command, Uuid::now_v7()).await?;
    assert_eq!(
        assignment_state(&s.pool, input.command).await?,
        Some(("completed".into(), Some(1)))
    );
    Ok(())
}

#[tokio::test]
async fn paid_handoff_preserves_one_unit_and_explicit_controls() -> TestResult {
    for (historical, auto) in [(false, true), (true, false)] {
        let (s, c, input) = fixture(historical, auto).await?;
        s.poll(s.other, c, 87).await?;
        assert_dispatch(&dispatch(&s, &input).await?, &s, &input);
        let row = command_row(&s.pool, input.command).await?;
        assert!(
            claim(&s, &row)
                .await?
                .expect("control claim at 8")
                .newly_claimed
        );
        assert_pending(&state(&s, &input, auto).await?, &input, true, 0);
    }
    Ok(())
}
