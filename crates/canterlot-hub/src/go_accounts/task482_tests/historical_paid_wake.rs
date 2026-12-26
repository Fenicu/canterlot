use super::*;
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::GO_SUBSCRIPTION;
use crate::quota_turns::{TurnWorkload, history::historical_workload_in_tx};
use crate::scheduler::Scheduler;

// В общем стенде есть два доступных профиля. Предшественник A остался только в архиве.
const CURRENT: &str = ACC_A;
const ALTERNATIVE: &str = ACC_B;
const PREDECESSOR: &str = "go-archived-predecessor";
const HISTORY_PROFILE: Uuid = Uuid::from_u128(0x5240_0000_0000_7000_8000_0000_0000_0001);

type FixtureResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct WakeCase {
    env: Env,
    conversation: Uuid,
    job: Uuid,
    scheduler: Scheduler,
    _connection: crate::session::ControlLease,
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct ContinuationState {
    hold_reasons: Value,
    run_slot: String,
    run_slot_input_id: Option<Uuid>,
    run_slot_attempt: Option<i32>,
    resume_pending: bool,
    resume_intent_generation: i64,
    wake_inputs: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct WakeJob {
    state: String,
    run_at: DateTime<Utc>,
    attempts: i32,
    result: Option<Value>,
}

async fn db_clock(conn: &mut sqlx::PgConnection) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(conn)
        .await
}

impl WakeCase {
    async fn new(intent: AccountIntent) -> FixtureResult<Self> {
        let env = setup(
            &[CURRENT, ALTERNATIVE],
            &["opencode"],
            &[MODEL_PAID],
            &[(CURRENT, 20, 20, 20), (ALTERNATIVE, 30, 30, 30)],
        )
        .await?;
        env.save_permissions(CURRENT, true, true).await?;
        env.save_permissions(ALTERNATIVE, true, true).await?;
        {
            let mut tx = crate::db::begin(&env.pool).await?;
            let current = go_policy::load_turn_cost_in_tx(&mut tx, env.owner()).await?;
            let now = db_clock(&mut tx).await?;
            go_policy::save_turn_cost_in_tx(&mut tx, env.owner(), 5, current.revision, now).await?;
            tx.commit().await?;
        }

        let context = ctx();
        let placed = place_on(&env, &context, "opencode", std::slice::from_ref(&intent)).await?;
        assert_eq!(placed.intent, intent);
        assert_eq!(placed.choice.account, CURRENT);
        assert_eq!(placed.choice.pricing, GoPricing::Paid);
        let conversation = placed.created.conversation_id;
        let exec = placed.created.execution.expect("named execution");
        activate_execution(&env, exec.execution_id).await?;
        sqlx::query(
            "update commands set delivery_state='completed', completed_at=clock_timestamp(),
                    result='{\"started\":true}' where id=$1 and kind='go_start'",
        )
        .bind(exec.command_id)
        .execute(&env.pool)
        .await?;
        assert!(matches!(
            dispatch(&env, &context, conversation).await?,
            crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, .. }
                if command_id == placed.submitted.command_id
        ));
        for receipt in [
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::Accepted,
        ] {
            apply_input_receipt(
                &env.pool,
                placed.submitted.command_id,
                1,
                receipt,
                Uuid::now_v7(),
            )
            .await?;
        }
        apply_run_finished(
            &env.pool,
            exec.execution_id,
            placed.submitted.command_id,
            Uuid::now_v7(),
        )
        .await?;
        {
            let mut tx = crate::db::begin(&env.pool).await?;
            let now = db_clock(&mut tx).await?;
            assert!(
                crate::quota_turns::complete_turn_in_tx(
                    &mut tx,
                    env.owner(),
                    placed.submitted.command_id,
                    now,
                )
                .await?
                .advanced_completion()
            );
            let (choice, accepted) = crate::go_named::continuation_choice_in_tx(
                &mut tx,
                env.owner(),
                conversation,
                &context,
            )
            .await?;
            assert_eq!(choice.account, CURRENT);
            let accepted = accepted.expect("persisted policy of the accepted input");
            assert!(matches!(
                (intent, accepted.intent),
                (AccountIntent::Auto, go_policy::NamedPolicyIntent::Auto)
                    | (
                        AccountIntent::Explicit(_),
                        go_policy::NamedPolicyIntent::Explicit
                    )
            ));
            tx.commit().await?;
        }

        let registry = Registry::new(HubTimers::default());
        let (connection, _commands) = registry
            .register(env.machine(), CONNECTION, vec![])
            .expect("synthetic connection");
        assert_eq!(registry.connection_id(env.machine()), Some(CONNECTION));
        let (dispatcher, _triggers) = crate::dispatcher::Dispatcher::channel();
        let scheduler = Scheduler::new(env.pool.clone(), dispatcher, Default::default())
            .with_limits(
                registry,
                LimitsConfig {
                    verify_backoff: vec![Duration::from_secs(1)],
                    stale_after: STALE,
                    ..LimitsConfig::default()
                },
            )
            .with_named_authority(Arc::new(PolicyNamedAuthority::new(price_book())));
        let case = Self {
            env,
            conversation,
            job: Uuid::now_v7(),
            scheduler,
            _connection: connection,
        };
        case.seed_wake().await?;
        Ok(case)
    }

    async fn publish_margin(&self, margin: u32) -> TestResult {
        let owner = self.env.owner();
        let connection = AuthenticatedConnection {
            machine_id: self.env.machine(),
            connection_id: CONNECTION,
        };
        let mut tx = crate::db::begin(&self.env.pool).await?;
        // Граница попытки должна покрывать завершение уже активированной пары.
        let now = db_clock(&mut tx).await?;
        go_usage::request_poll_in_tx(&mut tx, owner, CURRENT, now).await?;
        sqlx::query(
            "update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2",
        )
        .bind(owner)
        .bind(CURRENT)
        .execute(&mut *tx)
        .await?;
        let started = go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: owner,
                account: CURRENT.into(),
                connection,
                restore_generation: RESTORE,
                reply_deadline: now + ChronoDuration::seconds(30),
            },
            now,
        )
        .await?;
        let PollStart::Started(started) = started else {
            panic!("expected current named poll: {started:?}");
        };
        assert_eq!(started.completion_boundary, 1);
        tx.commit().await?;

        let mut tx = crate::db::begin(&self.env.pool).await?;
        let received = db_clock(&mut tx).await?;
        // Сброс укладывается в часовой горизонт, поэтому прогноз темпа не скрывает оценку нагрузки.
        let reset = received + ChronoDuration::minutes(10);
        let make_window = || GoUsagePollWindow {
            status: GoUsageWindowStatus::Ok as i32,
            percent: Some(100 - margin),
            resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive timestamp"),
            resets_at_nanos: reset.timestamp_subsec_nanos(),
        };
        let wire = started.to_wire();
        let reply = GoUsagePollResult {
            account: wire.account,
            profile_id: wire.profile_id,
            binding_revision: wire.binding_revision,
            attempt: wire.attempt,
            restore_generation: wire.restore_generation,
            connection_id: wire.connection_id,
            success: Some(GoUsagePollSuccess {
                fetched_at_ms: u64::try_from(received.timestamp_millis())?,
                rolling: Some(make_window()),
                weekly: Some(make_window()),
                monthly: Some(make_window()),
            }),
            failure: None,
        };
        let recorded = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: owner,
                connection,
                restore_generation: RESTORE,
                hub_received_at: received,
                next_due_at: received + ChronoDuration::minutes(10),
            },
            &reply,
        )
        .await?;
        assert!(
            matches!(recorded, RecordedPollReply::Published { .. }),
            "{recorded:?}"
        );
        assert!(
            go_usage::has_current_named_provenance_in_tx(&mut tx, owner, CURRENT, wire.attempt)
                .await?
        );
        tx.commit().await?;
        Ok(())
    }

    async fn tick_time(&self, run_at: DateTime<Utc>) -> FixtureResult<DateTime<Utc>> {
        Ok(run_at.max(db_clock(&mut *self.env.pool.acquire().await?).await?))
    }

    async fn seed_wake(&self) -> TestResult {
        let old_reset = whole_micros(at(-40));
        let hold = crate::model::HoldReason::QuotaExhausted {
            provider: GO_SUBSCRIPTION.into(),
            account: CURRENT.into(),
            window: "five_hour".into(),
            wake_at: old_reset,
            unmetered: false,
        };
        let payload = json!({
            "provider": GO_SUBSCRIPTION,
            "account": CURRENT,
            "window": "five_hour",
        });
        let mut tx = crate::db::begin(&self.env.pool).await?;
        let now = db_clock(&mut tx).await?;
        sqlx::query(
            "insert into quota_episodes
               (id,owner_id,subscription,account,kind,window_kind,resets_at,opened_at)
             values($1,$2,'opencode',$3,'quota','five_hour',$4,$4)",
        )
        .bind(Uuid::now_v7())
        .bind(self.env.owner())
        .bind(CURRENT)
        .bind(old_reset)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update conversations set crunch_enabled=true, resume_pending=true,
                    resume_pending_until=null where id=$1",
        )
        .bind(self.conversation)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
            .bind(self.conversation)
            .bind(json!([hold]))
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
             values($1,'wake',$2,$3,$4,$5)",
        )
        .bind(self.job)
        .bind(self.env.owner())
        .bind(self.conversation)
        .bind(now)
        .bind(&payload)
        .execute(&mut *tx)
        .await?;
        crate::quota_store::record_wake_epoch_in_tx(
            &mut tx,
            self.env.owner(),
            self.conversation,
            self.job,
            &crate::crunch::wake_reason_key_from_payload(&payload),
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn job(&self) -> Result<WakeJob, sqlx::Error> {
        sqlx::query_as("select state, run_at, attempts, result from scheduled_jobs where id=$1")
            .bind(self.job)
            .fetch_one(&self.env.pool)
            .await
    }

    async fn continuation(&self) -> Result<ContinuationState, sqlx::Error> {
        sqlx::query_as(
            "select q.hold_reasons,q.run_slot,q.run_slot_input_id,q.run_slot_attempt,
                    c.resume_pending,c.resume_intent_generation,
                    (select count(*) from inputs i where i.conversation_id=c.id
                     and i.idempotency_key like 'wake:%') as wake_inputs
               from conversations c join queue_state q on q.conversation_id=c.id where c.id=$1",
        )
        .bind(self.conversation)
        .fetch_one(&self.env.pool)
        .await
    }

    async fn insert_history(&self, conn: &mut sqlx::PgConnection) -> TestResult {
        // Архивная обязанность без пары пинов не даёт подтверждения независимости.
        sqlx::query(
            "insert into go_purged_paid_workload
               (owner_id,subscription,account,source_profile_id,unresolved_paid)
             values($1,'opencode',$2,$3,1)",
        )
        .bind(self.env.owner())
        .bind(PREDECESSOR)
        .bind(HISTORY_PROFILE)
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn assert_forecast(&self, margin: u32, historical_paid: u64) -> TestResult {
        let pair = QuotaPair::new(GO_SUBSCRIPTION, CURRENT)?;
        let mut conn = self.env.pool.acquire().await?;
        let snapshot = historical_workload_in_tx(&mut conn, self.env.owner(), &pair).await?;
        assert_eq!(snapshot.base, TurnWorkload::default());
        if historical_paid == 0 {
            assert!(snapshot.additional.is_empty(), "{snapshot:?}");
        } else {
            let [source] = snapshot.additional.as_slice() else {
                panic!("expected exactly one historical cohort: {snapshot:?}");
            };
            assert_eq!(source.account, PREDECESSOR);
            assert_eq!(source.profile_id, Some(HISTORY_PROFILE));
            assert_ne!(source.profile_id, Some(profile_for(CURRENT)));
            assert_eq!(source.confirmed_pin_id, None);
            assert_eq!(
                (
                    source.live_paid,
                    source.unreflected_paid,
                    source.purged_paid
                ),
                (0, 0, 1)
            );
        }
        drop(conn);

        // Прогноз продолжения читается после снятия удержания под точкой сохранения.
        // Та же временная форма очереди нужна для оценки закреплённой пары.
        let mut tx = crate::db::begin(&self.env.pool).await?;
        crate::conversations::lock_owner(&mut tx, self.env.owner()).await?;
        sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
            .bind(self.conversation)
            .execute(&mut *tx)
            .await?;
        let preview = preview_go_route_in_tx(
            &mut tx,
            &route_query(&self.env, &[AccountIntent::Auto], Actor::Owner),
            &ctx(),
        )
        .await?;
        tx.rollback().await?;
        assert_eq!(preview.chosen_account(), Some(ALTERNATIVE), "{preview:?}");
        let trace = preview
            .candidate("opencode", MODEL_PAID)
            .expect("named paid Auto route")
            .accounts
            .iter()
            .find(|row| row.account == CURRENT)
            .expect("pinned account was considered");
        let Some(facts) = trace.score.as_ref() else {
            panic!("expected paid Auto score for the pinned account: {trace:?}");
        };
        assert_eq!(facts.margin, f64::from(margin));
        assert_eq!(facts.k, 5);
        assert_eq!((facts.active_paid, facts.awaiting_reflection_paid), (0, 0));
        assert_eq!(facts.historical_paid, historical_paid);
        assert_eq!(facts.unobserved, historical_paid);
        assert_eq!(
            facts.score,
            f64::from(margin) - if historical_paid == 1 { 10.0 } else { 5.0 }
        );
        use crate::session_tools::go_selection::Refusal;
        let expected = if facts.score == 0.0 {
            Refusal::ScoreNotPositive
        } else {
            Refusal::Outranked
        };
        assert_eq!(trace.refusal, Some(expected));
        Ok(())
    }

    async fn assert_retry(
        &self,
        before: &ContinuationState,
        due: &WakeJob,
        report: crate::scheduler::TickReport,
    ) -> FixtureResult<WakeJob> {
        assert_eq!(
            (
                report.retried,
                report.fired,
                report.cancelled,
                report.failed
            ),
            (1, 0, 0, 0)
        );
        let retry = self.job().await?;
        assert_eq!(retry.state, "pending");
        assert!(retry.run_at > due.run_at);
        assert_eq!(retry.attempts, due.attempts);
        assert_eq!(retry.result, None);
        assert_eq!(&self.continuation().await?, before);
        assert_eq!(
            assignment_count(&self.env.pool, self.env.owner(), CURRENT).await?,
            1
        );
        assert_eq!(
            assignment_count(&self.env.pool, self.env.owner(), ALTERNATIVE).await?,
            0
        );
        Ok(retry)
    }

    async fn assert_fired(&self, before: &ContinuationState, at: DateTime<Utc>) -> TestResult {
        let report = self.scheduler.tick(self.tick_time(at).await?).await?;
        assert_eq!(
            (
                report.retried,
                report.fired,
                report.cancelled,
                report.failed
            ),
            (0, 1, 0, 0)
        );
        let job = self.job().await?;
        assert_eq!(job.state, "fired");
        let result = job.result.expect("wake result");
        let input = Uuid::parse_str(result["input_id"].as_str().expect("wake input"))?;
        let (account, profile, revision, billing, state): (String, Uuid, Uuid, String, String) =
            sqlx::query_as(
                "select a.account,b.profile_id,b.binding_revision,a.billing,a.state
                   from inputs i join quota_turn_assignments a on a.turn_id=i.command_id
                   join go_command_bindings b on b.command_id=i.command_id
                  where i.id=$1 and i.conversation_id=$2 and i.idempotency_key=$3",
            )
            .bind(input)
            .bind(self.conversation)
            .bind(format!("wake:{}", self.job))
            .fetch_one(&self.env.pool)
            .await?;
        assert_eq!(account, CURRENT);
        assert_eq!(profile, profile_for(CURRENT));
        assert_eq!(revision, revision_for(CURRENT));
        assert_eq!((billing.as_str(), state.as_str()), ("paid", "assigned"));
        assert_eq!(
            assignment_count(&self.env.pool, self.env.owner(), CURRENT).await?,
            2
        );
        assert_eq!(
            assignment_count(&self.env.pool, self.env.owner(), ALTERNATIVE).await?,
            0
        );
        let after = self.continuation().await?;
        assert_eq!(after.hold_reasons, json!([]));
        assert!(!after.resume_pending);
        assert_eq!(
            after.resume_intent_generation,
            before.resume_intent_generation + 1
        );
        assert_eq!(
            (
                after.run_slot.as_str(),
                after.run_slot_input_id,
                after.run_slot_attempt
            ),
            ("free", None, None)
        );
        assert_eq!(after.wake_inputs, 1);
        Ok(())
    }
}

#[tokio::test]
async fn auto_wake_retries_at_zero_then_reserves_at_positive_one() -> TestResult {
    let case = WakeCase::new(AccountIntent::Auto).await?;
    case.publish_margin(10).await?;
    case.insert_history(&mut *case.env.pool.acquire().await?)
        .await?;
    case.assert_forecast(10, 1).await?;
    let due = case.job().await?;
    let before = case.continuation().await?;
    assert!(before.resume_pending);
    assert_eq!(
        before.hold_reasons.as_array().expect("hold reasons").len(),
        1
    );
    assert_eq!(
        (
            before.run_slot.as_str(),
            before.run_slot_input_id,
            before.run_slot_attempt
        ),
        ("free", None, None)
    );
    assert_eq!(before.wake_inputs, 0);
    let report = case
        .scheduler
        .tick(case.tick_time(due.run_at).await?)
        .await?;
    let retry = case.assert_retry(&before, &due, report).await?;

    case.publish_margin(11).await?;
    case.assert_forecast(11, 1).await?;
    case.assert_fired(&before, retry.run_at).await
}

#[tokio::test]
async fn explicit_wake_at_auto_score_zero_preserves_the_pinned_choice() -> TestResult {
    let case = WakeCase::new(AccountIntent::Explicit(CURRENT.into())).await?;
    case.publish_margin(10).await?;
    case.insert_history(&mut *case.env.pool.acquire().await?)
        .await?;
    case.assert_forecast(10, 1).await?;
    let before = case.continuation().await?;
    case.assert_fired(&before, case.job().await?.run_at).await
}

#[tokio::test]
async fn auto_wake_observes_history_committed_while_waiting_for_owner() -> TestResult {
    let case = WakeCase::new(AccountIntent::Auto).await?;
    case.publish_margin(10).await?;
    case.assert_forecast(10, 0).await?;
    let due = case.job().await?;
    let before = case.continuation().await?;
    let mut holder = crate::db::begin(&case.env.pool).await?;
    crate::conversations::lock_owner(&mut holder, case.env.owner()).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let wake = case.scheduler.tick(case.tick_time(due.run_at).await?);
    tokio::pin!(wake);
    tokio::select! {
        early = &mut wake => panic!("wake did not wait for the owner fence: {early:?}"),
        signal = wait_for_owner_blocker(&case.env.pool, pid) => signal?,
    }

    case.insert_history(&mut holder).await?;
    holder.commit().await?;
    let report = wake.await?;
    case.assert_forecast(10, 1).await?;
    case.assert_retry(&before, &due, report).await?;
    Ok(())
}

async fn wait_for_owner_blocker(pool: &PgPool, holder: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_stat_activity
                   where datname=current_database() and $1=any(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}
