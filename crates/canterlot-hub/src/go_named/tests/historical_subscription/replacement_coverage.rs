use super::*;
use canterlot_proto::worker::v1::{JournalOpened, RunEnd, RunFinished, record_body::Body};

struct PaidTurn {
    env: Env,
    execution: Uuid,
    journal: Uuid,
    command: Uuid,
}

impl PaidTurn {
    async fn begin(
        scenario: &Scenario,
        seed: Seed,
        source: Source,
        content: &str,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let env = Env {
            choice: scenario.choice(scenario.primary, source).await?,
            pool: scenario.pool.clone(),
            seed,
        };
        open_code_chat(&env.pool, env.seed.conversation_id).await?;
        let mut tx = crate::db::begin(&env.pool).await?;
        let now = test_db_clock(&mut tx).await?;
        bind_chat_in_tx(
            &mut tx,
            scenario.owner,
            env.seed.conversation_id,
            &env.choice,
            now,
            &validation_context(),
        )
        .await?;
        let started = start_execution_in_tx(
            &mut tx,
            scenario.owner,
            env.seed.conversation_id,
            &env.choice,
            Uuid::now_v7(),
            now,
            &validation_context(),
        )
        .await?;
        tx.commit().await?;
        let execution = started.execution_id;
        crate::executions::set_state(
            &env.pool,
            execution,
            ExecutionState::Starting,
            None,
            Uuid::now_v7(),
        )
        .await?;
        let mut tx = crate::db::begin(&env.pool).await?;
        crate::executions::set_state_in_tx_with_start_receipt(
            &mut tx,
            execution,
            ExecutionState::Running,
            None,
            Uuid::now_v7(),
            scenario.primary,
        )
        .await?;
        tx.commit().await?;

        let journal = Uuid::now_v7();
        purge_test_journal(
            &env,
            journal,
            1,
            Body::JournalOpened(JournalOpened {
                execution_id: execution.to_string(),
                generation: started.generation.try_into()?,
                supervisor_protocol_version: 1,
            }),
        )
        .await?;
        let mut tx = crate::db::begin(&env.pool).await?;
        let now = test_db_clock(&mut tx).await?;
        let command = submit_input_in_tx(
            &mut tx,
            &SubmitInput {
                owner_id: scenario.owner,
                conversation_id: env.seed.conversation_id,
                idempotency_key: format!("coverage-paid-{}", env.seed.conversation_id),
                content: text(content),
                received_at: now,
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &env.choice,
            now,
            &validation_context(),
        )
        .await?
        .command_id;
        tx.commit().await?;
        claim_purge_test_input(&env, command).await?;
        for receipt in [InputReceipt::TransmissionStarted, InputReceipt::Accepted] {
            apply_input_receipt(&env.pool, command, 1, receipt, Uuid::now_v7()).await?;
        }
        let binding = read_command(&env.pool, command)
            .await?
            .expect("input binding");
        assert_eq!(
            (binding.profile_id, binding.binding_revision),
            (source.profile, source.revision)
        );
        assert_eq!(
            assignment_state(&env.pool, command).await?,
            Some(("active".into(), None))
        );
        Ok(Self {
            env,
            execution,
            journal,
            command,
        })
    }

    async fn finish(&self, sequence: i64) -> TestResult {
        purge_test_journal(
            &self.env,
            self.journal,
            2,
            Body::RunFinished(RunFinished {
                execution_id: self.execution.to_string(),
                input_command_id: self.command.to_string(),
                duration_ms: 1000,
                end: RunEnd::Completed as i32,
                ..Default::default()
            }),
        )
        .await?;
        assert_eq!(
            assignment_state(&self.env.pool, self.command).await?,
            Some(("completed".into(), Some(sequence))),
            "old named input did not complete through the supervisor journal"
        );
        Ok(())
    }

    async fn purge(&self) -> TestResult {
        stop_execution(&self.env, self.execution).await?;
        crate::deletion::trash(
            &self.env.pool,
            self.env.seed.owner_id,
            self.env.seed.conversation_id,
            "coverage-trash",
            Uuid::now_v7(),
        )
        .await?;
        purge_test_conversation(&self.env, self.execution, self.command).await
    }
}

async fn poll_state(
    scenario: &Scenario,
    source: Source,
) -> Result<go_usage::PollState, sqlx::Error> {
    Ok(go_usage::load_poll_state_in_tx(
        &mut *scenario.pool.acquire().await?,
        scenario.owner,
        source.account,
    )
    .await?
    .expect("poll state"))
}

async fn replace(scenario: &Scenario) -> Result<Source, Box<dyn std::error::Error + Send + Sync>> {
    let replacement = Source::fresh(ACCOUNT);
    scenario.report(scenario.primary, &[ACCOUNT], &[]).await?;
    scenario
        .snapshot_reject(ORIGINAL, SnapshotReject::SourceMissing)
        .await?;
    scenario
        .report(scenario.primary, &[], &[replacement])
        .await?;
    scenario
        .snapshot_reject(replacement, SnapshotReject::SourceMismatch)
        .await?;
    scenario.enable(replacement.account).await?;
    Ok(replacement)
}

async fn publish(scenario: &Scenario, started: &go_usage::StartedPoll, percent: u32) -> TestResult {
    let snapshot = scenario.publish_poll(started, percent).await?;
    assert_eq!(snapshot.profile_id, started.request.profile_id);
    assert_eq!(snapshot.binding_revision, started.request.binding_revision);
    assert_eq!(snapshot.completion_boundary, started.completion_boundary);
    let kind: String = sqlx::query_scalar(
        "select poll_kind from go_usage_snapshots
          where owner_id=$1 and provider='opencode' and account=$2 and attempt=$3",
    )
    .bind(scenario.owner)
    .bind(&started.request.account)
    .bind(i64::try_from(snapshot.attempt)?)
    .fetch_one(&scenario.pool)
    .await?;
    assert_eq!(kind, "named");
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut *scenario.pool.acquire().await?,
            scenario.owner,
            &started.request.account,
            snapshot.attempt,
        )
        .await?
    );
    Ok(())
}

async fn observation(
    scenario: &Scenario,
    turn: &PaidTurn,
    source: Source,
    published: Option<u64>,
) -> Result<(i64, u64, bool), Box<dyn std::error::Error + Send + Sync>> {
    let state = poll_state(scenario, source).await?;
    assert_eq!(state.completion_seq, 1);
    assert!(state.outstanding.is_none());
    if let Some(attempt) = published {
        assert_eq!(state.last_success_attempt, Some(attempt));
    }

    let workload = purge_test_workload(&turn.env).await?;
    assert_eq!((workload.active_paid, workload.uncertain_paid), (0, 0));
    // Допуск делегата с явным выбором проверяет права отдельно от расчёта Авто.
    scenario
        .submit_probe(scenario.primary, source, DELEGATE, explicit(source))
        .await?;
    let denied = score_denied(
        scenario
            .submit_probe(scenario.primary, source, DELEGATE, AccountIntent::Auto)
            .await,
    );
    scenario.assert_workload(scenario.independent, 0).await?;
    scenario
        .submit_probe(
            scenario.other,
            scenario.independent,
            DELEGATE,
            AccountIntent::Auto,
        )
        .await?;
    Ok((
        state.covered_completion_seq,
        workload.awaiting_reflection_paid,
        denied,
    ))
}

#[tokio::test]
async fn replacement_poll_does_not_cover_live_predecessor_completion() -> TestResult {
    let (s, seed) = configured_pairs().await?;
    let turn = PaidTurn::begin(&s, seed, ORIGINAL, CANARY).await?;
    turn.finish(1).await?;
    assert_eq!(observation(&s, &turn, ORIGINAL, None).await?, (0, 1, true));

    let replacement = replace(&s).await?;
    let poll = s.start_poll(s.primary, replacement).await?;
    assert_eq!(poll.completion_boundary, 1);
    publish(&s, &poll, 87).await?;
    let live = observation(&s, &turn, replacement, Some(poll.request.attempt)).await?;
    turn.purge().await?;
    assert_eq!(s.live_assignments().await?, 0);
    assert!(s.archive().await?.is_empty());
    let purged = observation(&s, &turn, replacement, Some(poll.request.attempt)).await?;
    assert_eq!(
        (live, purged),
        ((0, 1, true), (0, 1, true)),
        "replacement poll covered the predecessor and admitted paid Auto before and after purge"
    );
    Ok(())
}

#[tokio::test]
async fn replacement_poll_does_not_cover_purged_predecessor_completion() -> TestResult {
    let (s, seed) = configured_pairs().await?;
    let turn = PaidTurn::begin(&s, seed, ORIGINAL, CANARY).await?;
    turn.finish(1).await?;
    turn.purge().await?;
    assert_eq!(s.live_assignments().await?, 0);
    assert!(s.archive().await?.is_empty());
    assert_eq!(observation(&s, &turn, ORIGINAL, None).await?, (0, 1, true));

    let replacement = replace(&s).await?;
    let poll = s.start_poll(s.primary, replacement).await?;
    assert_eq!(poll.completion_boundary, 1);
    publish(&s, &poll, 87).await?;
    assert_eq!(
        observation(&s, &turn, replacement, Some(poll.request.attempt)).await?,
        (0, 1, true),
        "replacement poll covered the purged predecessor and admitted paid Auto"
    );
    Ok(())
}

#[tokio::test]
async fn continuous_rotation_covers_purged_completion() -> TestResult {
    let (s, seed) = configured_pairs().await?;
    let turn = PaidTurn::begin(&s, seed, ORIGINAL, CANARY).await?;
    turn.finish(1).await?;
    turn.purge().await?;
    assert_eq!(observation(&s, &turn, ORIGINAL, None).await?, (0, 1, true));

    // Форма объявления после штатной ротации с подтверждением той же подписки.
    let rotated = Source {
        revision: REV_B,
        ..ORIGINAL
    };
    s.report(s.primary, &[ACCOUNT], &[rotated]).await?;
    s.snapshot_reject(rotated, SnapshotReject::SourceMismatch)
        .await?;
    let poll = s.start_poll(s.primary, rotated).await?;
    assert_eq!(poll.completion_boundary, 1);
    publish(&s, &poll, 87).await?;
    assert_eq!(
        observation(&s, &turn, rotated, Some(poll.request.attempt)).await?,
        (1, 0, false)
    );
    Ok(())
}

#[tokio::test]
async fn replacement_poll_started_before_old_completion_cannot_cover_it() -> TestResult {
    let (s, seed) = configured_pairs().await?;
    let turn = PaidTurn::begin(&s, seed, ORIGINAL, CANARY).await?;
    let replacement = replace(&s).await?;
    let poll = s.start_poll(s.primary, replacement).await?;
    assert_eq!(poll.completion_boundary, 0);
    turn.finish(1).await?;
    let state = poll_state(&s, replacement).await?;
    assert!(state.pending_refresh);
    assert_eq!(
        state.outstanding.expect("active poll").completion_boundary,
        0
    );

    publish(&s, &poll, 87).await?;
    let attempt = Some(poll.request.attempt);
    assert_eq!(
        observation(&s, &turn, replacement, attempt).await?,
        (0, 1, true)
    );
    turn.purge().await?;
    assert_eq!(
        observation(&s, &turn, replacement, attempt).await?,
        (0, 1, true)
    );
    Ok(())
}

async fn new_chat(s: &Scenario) -> Seed {
    Seed {
        owner_id: s.owner,
        machine_id: s.primary,
        conversation_id: testkit::seed_conversation(&s.pool, s.owner, s.primary).await,
    }
}

async fn score(
    s: &Scenario,
    source: Source,
    margin: f64,
) -> Result<f64, Box<dyn std::error::Error + Send + Sync>> {
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    let (thresholds, turn_cost) =
        crate::go_accounts::load_choice_admission_in_tx(&mut tx, s.owner).await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, source.account).expect("synthetic pair");
    let facts = quota_lifecycle::load_selector_account_facts_in_tx(
        &mut tx,
        &quota_lifecycle::SelectorFactsRequest {
            owner_id: s.owner,
            machine_id: s.primary,
            harness: "opencode",
            account: source.account,
            pair: &pair,
            billing: BillingEvidence::Paid,
            thresholds,
            expected_minutes: DEFAULT_EXPECTED_MINUTES,
            stale_after: Duration::from_secs(300),
            turn_cost,
            now,
        },
    )
    .await?;
    tx.rollback().await?;
    let headroom = facts.headroom.expect("current named score");
    assert_eq!((headroom.margin, headroom.turn_cost), (margin, 5));
    Ok(headroom.score)
}

#[tokio::test]
async fn followup_replacement_poll_leaves_late_predecessor_uncovered() -> TestResult {
    let (s, seed) = configured_pairs().await?;
    let turn = PaidTurn::begin(&s, seed, ORIGINAL, CANARY).await?;
    let replacement = replace(&s).await?;
    let first = s.start_poll(s.primary, replacement).await?;
    assert_eq!(first.completion_boundary, 0);
    turn.finish(1).await?;
    publish(&s, &first, 87).await?;
    s.enable(replacement.account).await?;
    assert_eq!(score(&s, replacement, 8.0).await?, -2.0);
    turn.purge().await?;

    let followup = s.start_poll(s.primary, replacement).await?;
    assert_eq!(followup.completion_boundary, 1);
    publish(&s, &followup, 87).await?;
    let result = observation(&s, &turn, replacement, Some(followup.request.attempt)).await?;
    assert_eq!(
        (result, score(&s, replacement, 8.0).await?),
        ((0, 1, true), -2.0),
        "follow-up poll retired the original source's late completion"
    );
    Ok(())
}

#[tokio::test]
async fn matching_poll_retires_only_its_cohort_through_its_cutoff() -> TestResult {
    let (s, seed) = configured_pairs().await?;
    let first = PaidTurn::begin(&s, seed, ORIGINAL, CANARY).await?;
    first.finish(1).await?;
    let third = PaidTurn::begin(&s, new_chat(&s).await, ORIGINAL, "synthetic third input").await?;
    let replacement = replace(&s).await?;
    let ready = s.start_poll(s.primary, replacement).await?;
    publish(&s, &ready, 79).await?;
    s.enable(replacement.account).await?;
    let second = PaidTurn::begin(
        &s,
        new_chat(&s).await,
        replacement,
        "synthetic replacement input",
    )
    .await?;
    second.finish(2).await?;

    let cutoff = s.start_poll(s.primary, replacement).await?;
    assert_eq!(cutoff.completion_boundary, 2);
    third.finish(3).await?;
    third.finish(3).await?;
    first.purge().await?;
    assert!(poll_state(&s, replacement).await?.pending_refresh);
    publish(&s, &cutoff, 79).await?;
    let state = poll_state(&s, replacement).await?;
    assert!(state.pending_refresh);
    assert_eq!(state.completion_seq, 3);
    assert!(state.outstanding.is_none());
    let workload = purge_test_workload(&third.env).await?;
    let denied = score_denied(
        s.submit_probe(s.primary, replacement, DELEGATE, AccountIntent::Auto)
            .await,
    );
    assert_eq!(
        (
            state.covered_completion_seq,
            workload.awaiting_reflection_paid,
            score(&s, replacement, 16.0).await?,
            denied
        ),
        (0, 2, 1.0, false),
        "interleaved completion coverage and Auto score"
    );
    Ok(())
}
