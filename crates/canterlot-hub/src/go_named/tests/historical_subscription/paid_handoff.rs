use super::*;
use crate::delivery::dispatch::dispatch_next_with_named_context;
use crate::go_accounts::{SubmitGoInputRequest, submit_go_input_in_tx};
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
    let context = policy_context();
    let placement = context.clone().with_turn(Some(NamedTurnContext::placement(
        s.owner,
        DELEGATE,
        NamedPolicyOrigin::NewChat,
        &intent,
        None,
    )?));
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    bind_chat_in_tx(&mut tx, s.owner, conversation, &choice, now, &placement).await?;
    let started = start_execution_in_tx(
        &mut tx,
        s.owner,
        conversation,
        &choice,
        Uuid::now_v7(),
        now,
        &placement,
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
    tx.commit().await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    let input = submit_go_input_in_tx(
        &mut tx,
        SubmitGoInputRequest {
            input: SubmitInput {
                owner_id: s.owner,
                conversation_id: conversation,
                idempotency_key: Uuid::now_v7().to_string(),
                content: text("synthetic handoff"),
                received_at: now,
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            choice: &choice,
            actor: DELEGATE,
            origin: NamedPolicyOrigin::NewChat,
            intent,
            approval: None,
            target_effort: None,
            context: &context,
        },
    )
    .await?;
    tx.commit().await?;
    assert_eq!(
        assignment_state(&s.pool, input.command_id).await?,
        Some(("assigned".into(), None)),
        "input writer must assign its exact command before dispatch"
    );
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
    let reading = s.start_poll(s.other, c).await?;
    let snapshot = s.publish_poll(&reading, 84).await?;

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
    drop(conn);
    assert_reading(&s, c, &snapshot, 84, historical).await?;
    Ok((s, c, input))
}

async fn assert_reading(
    s: &Scenario,
    c: Source,
    published: &go_usage::PublishedSnapshot,
    used: u32,
    historical: bool,
) -> TestResult {
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    let (thresholds, turn_cost) =
        crate::go_accounts::load_choice_admission_in_tx(&mut tx, s.owner).await?;
    assert_eq!(thresholds.five_hour, 95.0);
    assert_eq!(turn_cost.get(), 5);
    let pair = QuotaPair::new(GO_SUBSCRIPTION, c.account)?;
    let facts = quota_lifecycle::load_named_selector_facts_in_tx(
        &mut tx,
        &quota_lifecycle::SelectorFactsRequest {
            owner_id: s.owner,
            machine_id: s.other,
            harness: "opencode",
            account: c.account,
            pair: &pair,
            billing: BillingEvidence::Paid,
            thresholds,
            expected_minutes: DEFAULT_EXPECTED_MINUTES,
            stale_after: policy_context().stale_after,
            turn_cost,
            now,
        },
        true,
    )
    .await?;
    assert!(facts.snapshot_current, "{facts:?}");
    let current = facts.last_success_snapshot.expect("current C reading");
    assert_eq!(current.attempt, published.attempt);
    assert_eq!(
        (
            current.machine_id,
            current.profile_id,
            current.binding_revision
        ),
        (s.other, c.profile, c.revision)
    );
    assert_eq!(u32::from(current.rolling.percent), used);
    assert!(current.rolling.resets_at <= now + ChronoDuration::minutes(DEFAULT_EXPECTED_MINUTES));
    assert!(
        go_usage::has_current_named_provenance_in_tx(&mut tx, s.owner, c.account, current.attempt)
            .await?
    );
    validate_paid_windows_for_new_turn(&facts.windows, thresholds)?;
    let headroom = facts.headroom.expect("current C headroom");
    let margin = f64::from(95 - used);
    assert_eq!(headroom.margin, margin);
    assert_eq!(facts.workload.unobserved_paid(), 1);
    assert_eq!(facts.historical_paid, u64::from(historical));
    assert_eq!(headroom.unobserved, 1 + u64::from(historical));
    // Запас селектора включает ещё один будущий ход. Проверяем уже назначенный.
    assert_eq!(
        headroom.score + f64::from(turn_cost.get()),
        margin - if historical { 10.0 } else { 5.0 }
    );
    tx.rollback().await?;
    Ok(())
}

async fn refresh(s: &Scenario, c: Source, used: u32, historical: bool) -> TestResult {
    let reading = s.start_poll(s.other, c).await?;
    let snapshot = s.publish_poll(&reading, used).await?;
    assert_reading(s, c, &snapshot, used, historical).await
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct State {
    account: String,
    actor: String,
    origin: String,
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
        "select b.account, p.actor, p.origin, p.intent, c.dispatch_attempt as attempt,
                c.delivery_state, c.dispatch_claimed_at is not null as claimed,
                c.proven_unsent_through, i.state as input_state, q.run_slot as slot,
                q.run_slot_input_id as slot_input, q.run_slot_attempt as slot_attempt,
                a.state as assignment, a.transmission_started_at is not null as transmitted
           from commands c join go_command_bindings b on b.command_id=c.id
           join go_command_policies p on p.command_id=c.id
           join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=c.conversation_id
           join quota_turn_assignments a on a.turn_id=c.id and a.account=b.account
                                       and a.billing='paid'
          where c.id=$1 and c.kind='go_input' and c.machine_id=$2 and i.id=$3",
    )
    .bind(input.command)
    .bind(s.other)
    .bind(input.id)
    .fetch_one(&s.pool)
    .await?;
    assert_eq!(
        (
            &*current.account,
            &*current.actor,
            &*current.origin,
            &*current.intent
        ),
        (
            C,
            "delegate",
            "new_chat",
            if auto { "auto" } else { "explicit" }
        )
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
        refresh(&s, c, used, true).await?;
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
        refresh(&s, c, used, true).await?;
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
    refresh(&s, c, 87, true).await?;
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
    refresh(&s, c, 87, true).await?;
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
    finish(s, c, input, replay, 1).await
}

async fn finish(
    s: Scenario,
    c: Source,
    input: Input,
    replay: outbox::Claim,
    attempt: i32,
) -> TestResult {
    use canterlot_proto::worker::v1::{JournalOpened, RunEnd, RunFinished, record_body::Body};
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(&s.pool, input.command, attempt, receipt, Uuid::now_v7()).await?;
    }
    assert_eq!(
        assignment_state(&s.pool, input.command).await?,
        Some(("uncertain".into(), None))
    );
    assert_eq!(
        apply_input_receipt(
            &s.pool,
            input.command,
            attempt,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::Accepted,
        }
    );
    let accepted = state(&s, &input, true).await?;
    assert_eq!(
        (&*accepted.input_state, &*accepted.slot),
        ("accepted", "running")
    );
    assert_eq!(accepted.slot_input, Some(input.id));

    let env = Env {
        choice: s.choice(s.other, c).await?,
        pool: s.pool.clone(),
        seed: Seed {
            owner_id: s.owner,
            machine_id: s.other,
            conversation_id: input.conversation,
        },
    };
    sqlx::query("insert into machine_credentials (machine_id, token_sha256) values ($1, $2)")
        .bind(s.other)
        .bind(env.seed.credential_digest())
        .execute(&s.pool)
        .await?;
    // Платный ход завершает запись журнала воркера. Освобождения слота недостаточно.
    let journal = Uuid::now_v7();
    purge_test_journal(
        &env,
        journal,
        1,
        Body::JournalOpened(JournalOpened {
            execution_id: input.execution.to_string(),
            generation: replay
                .row
                .execution_generation
                .expect("execution generation")
                .try_into()?,
            supervisor_protocol_version: 1,
        }),
    )
    .await?;
    purge_test_journal(
        &env,
        journal,
        2,
        Body::RunFinished(RunFinished {
            execution_id: input.execution.to_string(),
            input_command_id: input.command.to_string(),
            duration_ms: 1000,
            end: RunEnd::Completed as i32,
            ..Default::default()
        }),
    )
    .await?;
    assert_eq!(state(&s, &input, true).await?.slot, "free");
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
        refresh(&s, c, 87, historical).await?;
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

async fn defer(s: &Scenario, c: Source, input: &Input, attempt: i32) -> TestResult {
    let result = dispatch(s, input).await?;
    assert!(
        matches!(result,DispatchOutcome::Dispatched{attempt:a,command_id,execution_id,..} if a==attempt && command_id==input.command && execution_id==input.execution),
        "{result:?}"
    );
    let row = command_row(&s.pool, input.command).await?;
    refresh(s, c, 87, true).await?;
    assert!(claim(s, &row).await?.is_none(), "issued at -2");
    let after = state(s, input, true).await?;
    assert_eq!(
        (
            &*after.delivery_state,
            &*after.input_state,
            &*after.slot,
            &*after.assignment,
            after.proven_unsent_through
        ),
        ("held", "queued", "free", "assigned", attempt)
    );
    assert!(!after.claimed && !after.transmitted);
    assert_eq!(
        command_row(&s.pool, input.command).await?.payload,
        row.payload
    );
    let proof: (String, i32, String, serde_json::Value, String) = sqlx::query_as(
        "select c.last_status,c.last_status_rank,c.result->>'reason',q.hold_reasons,e.state
         from commands c join queue_state q on q.conversation_id=c.conversation_id
         join executions e on e.id=c.execution_id where c.id=$1",
    )
    .bind(input.command)
    .fetch_one(&s.pool)
    .await?;
    assert_eq!(
        proof,
        (
            "dispatch_deferred".into(),
            3,
            "score_not_positive".into(),
            json!([]),
            "running".into()
        )
    );
    refresh(s, c, 84, true).await?;
    Ok(())
}

#[tokio::test]
async fn paid_auto_recovers_on_same_execution_after_refusal() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    defer(&s, c, &input, 1).await?;
    assert!(matches!(
        dispatch(&s, &input).await?,
        DispatchOutcome::Dispatched { attempt: 2, .. }
    ));
    let row = command_row(&s.pool, input.command).await?;
    assert_eq!(row.execution_id, Some(input.execution));
    assert_eq!(
        apply_input_receipt(
            &s.pool,
            input.command,
            1,
            InputReceipt::Stored,
            Uuid::now_v7()
        )
        .await?,
        ApplyOutcome::Ignored(crate::delivery::receipts::Ignored::StaleAttempt)
    );
    let issued = claim(&s, &row).await?.expect("positive retry");
    assert!(issued.newly_claimed);
    transport(&s, &issued, false).await?;
    finish(s, c, input, issued, 2).await
}

#[tokio::test]
async fn paid_auto_repeated_refusal_then_purge_is_free() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    defer(&s, c, &input, 1).await?;
    defer(&s, c, &input, 2).await?;
    purge(s, c, input, 0).await
}

async fn purge(s: Scenario, c: Source, input: Input, unresolved: i64) -> TestResult {
    let env = Env {
        choice: s.choice(s.other, c).await?,
        pool: s.pool.clone(),
        seed: Seed {
            owner_id: s.owner,
            machine_id: s.other,
            conversation_id: input.conversation,
        },
    };
    stop_execution(&env, input.execution).await?;
    crate::deletion::trash(
        &s.pool,
        s.owner,
        input.conversation,
        "trash-refused",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, input.execution, input.command).await?;
    let archived = s.archive().await?;
    assert_eq!(
        archived.iter().map(|(_, _, count)| count).sum::<i64>(),
        unresolved,
        "{archived:?}"
    );
    Ok(())
}

#[tokio::test]
async fn paid_auto_revocation_after_refusal_prevents_retry() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    defer(&s, c, &input, 1).await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let revision = crate::go_policy::load_account_permissions_in_tx(&mut tx, s.owner, C)
        .await?
        .revision;
    let now = test_db_clock(&mut tx).await?;
    go_sources::save_permissions_in_tx(
        &mut tx,
        s.owner,
        C,
        &GoAccountPermissionsBody {
            auto_enabled: false,
            delegates_allowed: true,
            base_revision: revision,
        },
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    s.enable(C).await?;
    assert!(!matches!(
        dispatch(&s, &input).await?,
        DispatchOutcome::Dispatched { .. }
    ));
    assert_eq!(
        assignment_state(&s.pool, input.command).await?,
        Some(("cancelled".into(), None))
    );
    Ok(())
}

#[tokio::test]
async fn paid_auto_purge_before_first_dispatch_has_no_charge() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    refresh(&s, c, 87, true).await?;
    assert_eq!(
        dispatch(&s, &input).await?,
        DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("score_not_positive")])
    );
    purge(s, c, input, 0).await
}

#[tokio::test]
async fn paid_auto_purge_before_retry_claim_has_no_charge() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    defer(&s, c, &input, 1).await?;
    assert!(matches!(
        dispatch(&s, &input).await?,
        DispatchOutcome::Dispatched { attempt: 2, .. }
    ));
    purge(s, c, input, 0).await
}

#[tokio::test]
async fn paid_auto_reclaimed_retry_is_not_refunded_by_its_prefix() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    defer(&s, c, &input, 1).await?;
    assert!(matches!(
        dispatch(&s, &input).await?,
        DispatchOutcome::Dispatched { attempt: 2, .. }
    ));
    let row = command_row(&s.pool, input.command).await?;
    let first = claim(&s, &row).await?.expect("retry claim");
    transport(&s, &first, true).await?;
    assert_eq!(state(&s, &input, true).await?.proven_unsent_through, 2);
    let reclaim = claim(&s, &row).await?.expect("retry reclaim");
    transport(&s, &reclaim, false).await?;
    refresh(&s, c, 87, true).await?;
    assert!(!claim(&s, &row).await?.expect("replay").newly_claimed);
    purge(s, c, input, 1).await
}

#[tokio::test]
async fn paid_auto_forecast_reads_cost_after_authority_wait() -> TestResult {
    for before_claim in [false, true] {
        let (s, _, input) = fixture(true, true).await?;
        if before_claim {
            assert_dispatch(&dispatch(&s, &input).await?, &s, &input);
        }
        let pool = s.pool.clone();
        let mut writer = crate::db::begin(&pool).await?;
        let now = test_db_clock(&mut writer).await?;
        crate::go_policy::save_turn_cost_in_tx(&mut writer, s.owner, 6, 0, now).await?;
        let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *writer)
            .await?;
        let task = tokio::spawn(async move {
            if before_claim {
                let row = command_row(&s.pool, input.command).await?;
                Ok::<_, sqlx::Error>(claim(&s, &row).await?.is_some())
            } else {
                Ok(matches!(
                    dispatch(&s, &input).await?,
                    DispatchOutcome::Dispatched { .. }
                ))
            }
        });
        let blocked = wait_backends_blocked(&pool, pid).await;
        writer.commit().await?;
        let issued = task.await??;
        blocked?;
        assert!(!issued, "stale positive score after cost change");
    }
    Ok(())
}

#[tokio::test]
async fn paid_auto_zero_cost_still_requires_positive_margin() -> TestResult {
    let (s, c, input) = fixture(true, true).await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    crate::go_policy::save_turn_cost_in_tx(&mut tx, s.owner, 0, 0, now).await?;
    tx.commit().await?;
    s.poll(s.other, c, 95).await?;
    assert_eq!(
        dispatch(&s, &input).await?,
        DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("score_not_positive")])
    );
    s.poll(s.other, c, 94).await?;
    assert_dispatch(&dispatch(&s, &input).await?, &s, &input);
    let row = command_row(&s.pool, input.command).await?;
    assert!(
        claim(&s, &row)
            .await?
            .expect("positive margin at zero cost")
            .newly_claimed
    );
    Ok(())
}
