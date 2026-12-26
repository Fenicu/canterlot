use super::*;
use crate::go_accounts::{
    GoDirectQuery, GoRoutePreview, GoRouteQuery, PinnedAssessment, assess_pinned_go_in_tx,
    preview_direct_go_route_in_tx,
};
use crate::model::HoldReason;
use crate::session_tools::{go_selection::Refusal, routing::RouteRequest};
use crate::{go_policy, quota_turns::history::historical_workload_in_tx};
use serde_json::json;

const FRESH: &str = "go-fresh";

async fn uncertain_predecessor(
    s: &Scenario,
    seed: Seed,
) -> Result<(Env, Uuid, Uuid), Box<dyn std::error::Error + Send + Sync>> {
    let env = Env {
        choice: s.choice(s.primary, ORIGINAL).await?,
        pool: s.pool.clone(),
        seed,
    };
    open_code_chat(&env.pool, env.seed.conversation_id).await?;
    // Источник уже измерен реальным писателем. Время операций берём после замера.
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    bind_chat_in_tx(
        &mut tx,
        s.owner,
        env.seed.conversation_id,
        &env.choice,
        now,
        &validation_context(),
    )
    .await
    .expect("bind A after its named measurement");
    let started = start_execution_in_tx(
        &mut tx,
        s.owner,
        env.seed.conversation_id,
        &env.choice,
        Uuid::now_v7(),
        now,
        &validation_context(),
    )
    .await
    .expect("start A after its named measurement");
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
        s.primary,
    )
    .await?;
    tx.commit().await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    let input = submit_input_in_tx(
        &mut tx,
        &SubmitInput {
            owner_id: s.owner,
            conversation_id: env.seed.conversation_id,
            idempotency_key: "historical-paid".into(),
            content: text(CANARY),
            received_at: now,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
        &env.choice,
        now,
        &validation_context(),
    )
    .await
    .expect("submit paid A after both initial confirmations");
    tx.commit().await?;
    claim_purge_test_input(&env, input.command_id).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(&env.pool, input.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    assert_eq!(
        assignment_state(&s.pool, input.command_id).await?,
        Some(("uncertain".into(), None))
    );
    Ok((env, started.execution_id, input.command_id))
}

async fn purge_predecessor(s: &Scenario, env: &Env, execution: Uuid, command: Uuid) -> TestResult {
    stop_execution(env, execution).await?;
    crate::deletion::trash(
        &s.pool,
        s.owner,
        env.seed.conversation_id,
        "historical-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(env, execution, command).await?;
    Ok(())
}

async fn withdraw_predecessor(s: &Scenario) -> TestResult {
    s.report(s.primary, &[ORIGINAL.account], &[]).await?;
    s.snapshot_reject(ORIGINAL, SnapshotReject::SourceMissing)
        .await?;

    Ok(())
}

async fn confirm_fresh(s: &Scenario, fresh: Source) -> TestResult {
    s.report(s.other, &[INDEPENDENT], &[s.independent, fresh])
        .await?;
    s.poll(s.other, fresh, 87).await?;
    s.confirm(s.other, fresh.account).await?;
    s.enable(fresh.account).await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    go_usage::request_poll_in_tx(&mut tx, s.owner, fresh.account, now).await?;
    tx.commit().await?;
    let named = s.start_poll(s.other, fresh).await?;
    s.publish_poll(&named, 87).await?;
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut *s.pool.acquire().await?,
            s.owner,
            fresh.account,
            named.request.attempt,
        )
        .await?
    );

    sqlx::query(
        "insert into machine_harnesses
           (machine_id,harness,provider,title,settings_midsession,permission_modes,
            models,settings_midsession_effort,account)
         values($1,'opencode','opencode','OpenCode',true,$2,$3,true,'owner')",
    )
    .bind(s.other)
    .bind(json!(["bypass"]))
    .bind(json!([{"id": MODEL_PAID, "efforts": ["medium"]}]))
    .execute(&s.pool)
    .await?;
    Ok(())
}

async fn archived_predecessor()
-> Result<(Scenario, Source), Box<dyn std::error::Error + Send + Sync>> {
    let (s, seed) = configured_pairs().await?;
    let (env, execution, command) = uncertain_predecessor(&s, seed).await?;
    purge_predecessor(&s, &env, execution, command).await?;
    withdraw_predecessor(&s).await?;
    let fresh = Source::fresh(FRESH);
    confirm_fresh(&s, fresh).await?;
    assert_eq!(s.live_assignments().await?, 0);
    assert_eq!(s.archive().await?, [(ACCOUNT.into(), Some(PROFILE), 1)]);
    for source in [ORIGINAL, s.independent, fresh] {
        let pair = QuotaPair::new(GO_SUBSCRIPTION, source.account)?;
        let mut conn = s.pool.acquire().await?;
        let public = quota_turns::turn_workload_in_tx(&mut conn, s.owner, &pair).await?;
        let history = historical_workload_in_tx(&mut conn, s.owner, &pair).await?;
        assert_eq!(history.base, public);
        if source.account == ORIGINAL.account {
            assert_eq!(public.active_paid, 1);
            assert_eq!(public.uncertain_paid, 1);
            assert_eq!(public.awaiting_reflection_paid, 0);
            assert!(history.additional.is_empty());
        } else {
            assert_eq!(public, quota_turns::TurnWorkload::default());
            if source.account == fresh.account {
                let [prior] = history.additional.as_slice() else {
                    panic!("expected exactly one historical cohort: {history:?}");
                };
                assert_eq!(
                    (&*prior.account, prior.profile_id),
                    (ACCOUNT, Some(PROFILE))
                );
                assert!(prior.confirmed_pin_id.is_some());
                assert_eq!(
                    (prior.live_paid, prior.unreflected_paid, prior.purged_paid),
                    (0, 0, 1)
                );
            } else {
                assert!(
                    history.additional.is_empty(),
                    "B lost pre-assignment independence: {history:?}"
                );
            }
        }
    }

    Ok((s, fresh))
}

async fn ranked(
    s: &Scenario,
    actor: Actor,
    pinned: Option<Source>,
) -> Result<GoRoutePreview, Box<dyn std::error::Error + Send + Sync>> {
    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    let context = policy_context();
    let request = RouteRequest {
        task_type: "__direct".into(),
        level: None,
        parent_harness: String::new(),
        parent_mode: "bypass".into(),
        explicit_mode: Some("bypass".into()),
        workdir: "/tmp/w".into(),
        remote: false,
    };
    let stale = Duration::from_secs(300);
    let intent = AccountIntent::Auto;
    let result = if let Some(source) = pinned {
        let choice = s.choice(s.other, source).await?;
        assess_pinned_go_in_tx(
            &mut tx,
            PinnedAssessment {
                query: &GoRouteQuery {
                    owner_id: s.owner,
                    machine_id: s.other,
                    request,
                    intents: vec![intent.clone()],
                    actor,
                    now,
                    stale,
                    force_busy: vec![],
                    schedule_rules: None,
                },
                choice: &choice,
                intent: &intent,
                effort: "medium",
                approval: None,
                bypass_soft_threshold: false,
                context: &context,
            },
        )
        .await?
    } else {
        preview_direct_go_route_in_tx(
            &mut tx,
            &GoDirectQuery {
                owner_id: s.owner,
                machine_id: s.other,
                harness: "opencode".into(),
                model: MODEL_PAID.into(),
                effort: Some("medium".into()),
                intent,
                actor,
                now,
                stale,
                request,
            },
            &context,
        )
        .await?
    };
    tx.rollback().await?;
    Ok(result)
}

#[tokio::test]
async fn paid_auto_history_changes_fresh_rank_and_pinned_score() -> TestResult {
    let (s, fresh) = archived_predecessor().await?;
    let mut observed = Vec::new();
    for (used, margin, expected_score) in [(87, 8.0, -2.0), (85, 10.0, 0.0), (84, 11.0, 1.0)] {
        s.poll(s.other, fresh, used).await?;
        for actor in [Actor::Owner, DELEGATE] {
            let competing = ranked(&s, actor, None).await?;
            let candidate = competing
                .candidate("opencode", MODEL_PAID)
                .expect("paid route");
            let independent = candidate
                .accounts
                .iter()
                .find(|a| a.account == INDEPENDENT)
                .expect("competing B");
            let score = independent.score.as_ref().expect("B scored");
            assert_eq!(
                (score.margin, score.k, score.unobserved, score.score),
                (8.0, 5, 0, 3.0)
            );

            let pinned = ranked(&s, actor, Some(fresh)).await?;
            let [trace] = pinned
                .candidate("opencode", MODEL_PAID)
                .expect("pinned paid route")
                .accounts
                .as_slice()
            else {
                panic!("unexpected pinned trace: {:?}", pinned.candidates);
            };
            assert_eq!(trace.account, fresh.account);
            let score = trace.score.as_ref().expect("C scored");
            assert_eq!((score.margin, score.k), (margin, 5));
            let exact = trace.refusal == Some(Refusal::ScoreNotPositive);
            observed.push((
                actor,
                margin,
                score.score,
                exact,
                pinned.chosen_account().map(str::to_owned),
                competing.chosen_account().map(str::to_owned),
            ));
            if expected_score > 0.0 {
                assert!(trace.refusal.is_none(), "positive C refused: {trace:?}");
            }
        }
    }
    let expected = [(8.0, -2.0), (10.0, 0.0), (11.0, 1.0)]
        .into_iter()
        .flat_map(|(margin, score)| {
            [Actor::Owner, DELEGATE].into_iter().map(move |actor| {
                (
                    actor,
                    margin,
                    score,
                    score <= 0.0,
                    (score > 0.0).then(|| fresh.account.to_owned()),
                    Some(INDEPENDENT.to_owned()),
                )
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(observed, expected);
    Ok(())
}

#[tokio::test]
async fn paid_auto_history_denies_new_owner_and_delegate_input_at_nonpositive_score() -> TestResult
{
    let (s, fresh) = archived_predecessor().await?;
    let mut denied = Vec::new();
    for used in [87, 85, 84] {
        s.poll(s.other, fresh, used).await?;
        for actor in [Actor::Owner, DELEGATE] {
            denied.push(score_denied(
                s.submit_probe(s.other, fresh, actor, AccountIntent::Auto)
                    .await,
            ));
        }
    }
    assert_eq!(denied, [true, true, true, true, false, false]);
    Ok(())
}

#[tokio::test]
async fn paid_auto_history_preserves_independent_explicit_free_and_hard_gate_controls() -> TestResult
{
    let (s, fresh) = archived_predecessor().await?;
    for actor in [Actor::Owner, DELEGATE] {
        s.submit_probe(s.other, fresh, actor, explicit(fresh))
            .await?;
        s.submit_probe(s.other, s.independent, actor, AccountIntent::Auto)
            .await?;
    }

    let mut tx = crate::db::begin(&s.pool).await?;
    let now = test_db_clock(&mut tx).await?;
    let cost = go_policy::load_turn_cost_in_tx(&mut tx, s.owner).await?;
    assert_eq!(cost.turn_cost, 5);
    go_policy::save_turn_cost_in_tx(&mut tx, s.owner, 0, cost.revision, now).await?;
    tx.commit().await?;
    for actor in [Actor::Owner, DELEGATE] {
        let pinned = ranked(&s, actor, Some(fresh)).await?;
        assert_eq!(pinned.chosen_account(), Some(fresh.account));
        let trace = &pinned
            .candidate("opencode", MODEL_PAID)
            .expect("paid route")
            .accounts[0];
        let score = trace.score.as_ref().expect("K=0 score");
        assert_eq!((score.k, score.margin, score.score), (0, 8.0, 8.0));
        s.submit_probe(s.other, fresh, actor, AccountIntent::Auto)
            .await?;
    }

    let held = testkit::seed_conversation(&s.pool, s.owner, s.other).await;
    let wake_at = test_db_clock(&mut *s.pool.acquire().await?).await? + ChronoDuration::hours(1);
    let hold = HoldReason::QuotaExhausted {
        provider: GO_SUBSCRIPTION.into(),
        account: fresh.account.into(),
        window: "weekly".into(),
        wake_at,
        unmetered: false,
    };
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(held)
        .bind(json!([hold]))
        .execute(&s.pool)
        .await?;
    for actor in [Actor::Owner, DELEGATE] {
        assert!(is_denied(
            s.submit_probe(s.other, fresh, actor, AccountIntent::Auto)
                .await,
            |err| matches!(err, NamedError::QuotaUnavailable("paid_hard_hold"))
        ));
    }
    sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
        .bind(held)
        .execute(&s.pool)
        .await?;
    sqlx::query("delete from go_usage_snapshots where owner_id=$1 and account=$2")
        .bind(s.owner)
        .bind(fresh.account)
        .execute(&s.pool)
        .await?;
    s.snapshot_reject(fresh, SnapshotReject::Missing).await?;
    let free = AuthorizedGoChoice {
        model: MODEL_FREE.into(),
        pricing: GoPricing::Free,
        ..s.choice(s.other, fresh).await?
    };
    for actor in [Actor::Owner, DELEGATE] {
        assert!(is_denied(
            s.submit_probe(s.other, fresh, actor, AccountIntent::Auto)
                .await,
            |err| matches!(err, NamedError::QuotaUnavailable("snapshot_missing"))
        ));
        s.submit_choice_probe(&free, actor, AccountIntent::Auto)
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn paid_auto_history_counts_live_and_uncovered_completion_under_another_label() -> TestResult
{
    let (s, seed) = configured_pairs().await?;
    let (_, _, command) = uncertain_predecessor(&s, seed).await?;
    withdraw_predecessor(&s).await?;
    let alias = Source {
        profile: ORIGINAL.profile,
        ..Source::fresh(FRESH)
    };
    confirm_fresh(&s, alias).await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, alias.account)?;
    let mut observed = Vec::new();
    for (live, completed) in [(1, 0), (0, 1)] {
        let snapshot =
            historical_workload_in_tx(&mut *s.pool.acquire().await?, s.owner, &pair).await?;
        assert_eq!(snapshot.base, quota_turns::TurnWorkload::default());
        let [cohort] = snapshot.additional.as_slice() else {
            panic!("expected one historical source: {snapshot:?}");
        };
        assert_eq!(cohort.profile_id, Some(alias.profile));
        assert_eq!(
            (
                cohort.live_paid,
                cohort.unreflected_paid,
                cohort.purged_paid
            ),
            (live, completed, 0)
        );
        let pinned = ranked(&s, DELEGATE, Some(alias)).await?;
        let trace = &pinned
            .candidate("opencode", MODEL_PAID)
            .expect("paid route")
            .accounts[0];
        let score = trace.score.as_ref().expect("historical estimate");
        observed.push((
            score.active_paid,
            score.awaiting_reflection_paid,
            serde_json::to_value(score)?["historical_paid"].as_u64(),
            score.unobserved,
            score.score,
            trace.refusal == Some(Refusal::ScoreNotPositive),
            score_denied(
                s.submit_probe(s.other, alias, DELEGATE, AccountIntent::Auto)
                    .await,
            ),
        ));
        if live == 1 {
            let mut tx = crate::db::begin(&s.pool).await?;
            let now = test_db_clock(&mut tx).await?;
            assert!(
                quota_turns::complete_turn_in_tx(&mut tx, s.owner, command, now)
                    .await?
                    .advanced_completion()
            );
            tx.commit().await?;
        }
    }
    assert_eq!(observed, [(0, 0, Some(1), 1, -2.0, true, true); 2]);
    Ok(())
}

#[tokio::test]
async fn paid_auto_history_does_not_double_count_a_purged_unit_under_its_profile_alias()
-> TestResult {
    let (s, seed) = configured_pairs().await?;
    let (env, execution, command) = uncertain_predecessor(&s, seed).await?;
    purge_predecessor(&s, &env, execution, command).await?;
    withdraw_predecessor(&s).await?;
    let alias = Source {
        profile: ORIGINAL.profile,
        ..Source::fresh(FRESH)
    };
    confirm_fresh(&s, alias).await?;
    s.assert_workload(alias, 1).await?;
    s.poll(s.other, alias, 84).await?;
    let pinned = ranked(&s, Actor::Owner, Some(alias)).await?;
    let trace = &pinned
        .candidate("opencode", MODEL_PAID)
        .expect("paid route")
        .accounts[0];
    let score = trace.score.as_ref().expect("paid score with base workload");
    assert_eq!(
        (score.active_paid, score.unobserved, score.score),
        (1, 1, 1.0)
    );
    assert_eq!(pinned.chosen_account(), Some(alias.account));
    s.submit_probe(s.other, alias, Actor::Owner, AccountIntent::Auto)
        .await?;
    Ok(())
}

#[tokio::test]
async fn paid_auto_history_preserves_exact_input_replay_with_one_reservation() -> TestResult {
    use crate::go_accounts::{GoAccountError, SubmitGoInputRequest, submit_go_input_in_tx};

    let (s, fresh) = archived_predecessor().await?;
    s.poll(s.other, fresh, 84).await?;
    let choice = s.choice(s.other, fresh).await?;
    let conversation = testkit::seed_conversation(&s.pool, s.owner, s.other).await;
    open_code_chat(&s.pool, conversation).await?;
    let now = test_db_clock(&mut *s.pool.acquire().await?).await?;
    let context = policy_context();
    let turn = context.clone().with_turn(Some(NamedTurnContext::placement(
        s.owner,
        DELEGATE,
        NamedPolicyOrigin::NewChat,
        &AccountIntent::Auto,
        None,
    )?));
    let input = SubmitInput {
        owner_id: s.owner,
        conversation_id: conversation,
        idempotency_key: "historical-replay".into(),
        content: text("synthetic replay probe"),
        received_at: now,
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let request = |input| SubmitGoInputRequest {
        input,
        choice: &choice,
        actor: DELEGATE,
        origin: NamedPolicyOrigin::NewChat,
        intent: AccountIntent::Auto,
        approval: None,
        target_effort: None,
        context: &context,
    };
    let mut tx = crate::db::begin(&s.pool).await?;
    bind_chat_in_tx(&mut tx, s.owner, conversation, &choice, now, &turn).await?;
    let admitted = submit_go_input_in_tx(&mut tx, request(input.clone())).await?;
    tx.commit().await?;
    assert_eq!(s.live_assignments().await?, 1);

    // Свежий ход ждёт, а точный повтор возвращает уже сохранённое назначение.
    s.poll(s.other, fresh, 87).await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let replayed = submit_go_input_in_tx(&mut tx, request(input.clone())).await?;
    assert_eq!(replayed, admitted);
    tx.commit().await?;
    assert_eq!(s.live_assignments().await?, 1);

    let mut tx = crate::db::begin(&s.pool).await?;
    let different = SubmitInput {
        idempotency_key: "historical-new-demand".into(),
        ..input
    };
    assert!(matches!(
        submit_go_input_in_tx(&mut tx, request(different)).await,
        Err(GoAccountError::Named(NamedError::QuotaUnavailable(
            "score_not_positive"
        )))
    ));
    tx.rollback().await?;
    Ok(())
}
