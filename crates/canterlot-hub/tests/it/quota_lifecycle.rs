//! Сквозные сценарии жизненного цикла общей квоты: первый захват outbox, резерв,
//! ручное разрешение, смена привязки A→B→A, настоящий SJ-факт предела и пробуждение.

use canterlot_hub::{
    blocks::ExecutionRef,
    config::LimitsConfig,
    crunch::{self, CrunchError, SpendOutcome},
    delivery::{
        ContentBlock, SubmitInput,
        dispatch::{BlockReason, DispatchOutcome, GateInputs, dispatch_next},
        submit_input,
    },
    executions,
    ingest::{Ingest, IngestOutcome, JournalKind},
    limit_settings::{self, LimitSettings},
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    machine_info, outbox,
    quota_identity::{BindingKey, BindingTarget, ProviderGroup, QuotaPair},
    quota_store::{
        self, EpisodeKind, GrantValidation, reset_override_in_tx, set_override_in_tx,
        validate_reserve_grant_in_tx,
    },
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{
    HarnessInfo, JournalOpened, JournalRecord, JournalRecords, LimitReached, LimitWindow,
    MachineReport, ModelInfo, RecordBody, record_body::Body,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn start() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap()
}

fn harness(name: &str, provider: &str, account: &str, models: &[&str]) -> HarnessInfo {
    HarnessInfo {
        harness: name.into(),
        provider: provider.into(),
        title: name.into(),
        account: account.into(),
        models: models
            .iter()
            .map(|id| ModelInfo {
                id: (*id).into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn report(pool: &PgPool, owner: Uuid, machine: Uuid, harnesses: Vec<HarnessInfo>) {
    let report = MachineReport {
        worker_version: "test".into(),
        allowed_roots: vec!["/tmp".into()],
        containment: "process_group".into(),
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses,
        ..Default::default()
    };
    machine_info::apply_report(pool, owner, machine, &report, Uuid::now_v7())
        .await
        .unwrap();
}

fn gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "instructions_v1".into()],
    }
}

fn text(value: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: value.into() }]
}

async fn submit(pool: &PgPool, seed: &Seed) -> canterlot_hub::delivery::SubmittedInput {
    submit_input(
        pool,
        SubmitInput {
            owner_id: seed.owner_id,
            conversation_id: seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: text("synthetic input"),
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap()
}

async fn live_seed(pool: &PgPool) -> (Seed, executions::StartedExecution) {
    let seed = testkit::seed(pool).await;
    sqlx::query(
        "update conversations
            set harness='synthetic', model='synthetic-small', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .execute(pool)
    .await
    .unwrap();
    let execution = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    (seed, execution)
}

async fn dispatch(pool: &PgPool, conversation: Uuid) -> (Uuid, i32) {
    match dispatch_next(pool, conversation, gate(), Uuid::now_v7())
        .await
        .unwrap()
    {
        DispatchOutcome::Dispatched {
            command_id,
            attempt,
            ..
        } => (command_id, attempt),
        other => panic!("expected dispatch, got {other:?}"),
    }
}

async fn command_row(pool: &PgPool, command_id: Uuid) -> outbox::CommandRow {
    sqlx::query_as::<_, outbox::CommandRow>(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn queue_holds(pool: &PgPool, conversation: Uuid) -> Vec<canterlot_hub::model::HoldReason> {
    let holds: Json<Vec<canterlot_hub::model::HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(pool)
            .await
            .unwrap();
    holds.0
}

fn has_weekly(holds: &[canterlot_hub::model::HoldReason], provider: &str, account: &str) -> bool {
    holds.iter().any(|hold| {
        matches!(
            hold,
            canterlot_hub::model::HoldReason::WeeklyReserve {
                provider: p,
                account: a,
                ..
            } if p == provider && a == account
        )
    })
}

fn has_quota(
    holds: &[canterlot_hub::model::HoldReason],
    provider: &str,
    account: &str,
    window: &str,
) -> bool {
    holds.iter().any(|hold| {
        matches!(
            hold,
            canterlot_hub::model::HoldReason::QuotaExhausted {
                provider: p,
                account: a,
                window: w,
                ..
            } if p == provider && a == account && w == window
        )
    })
}

/// Первый захват outbox фиксирует назначение и не обходит резерв, проснувшийся между
/// диспетчеризацией и отправкой. Заблокированный ввод возвращается в очередь тот же.
async fn reserve_race_blocks_before_claim_and_retry_stamps_new_attempt(pool: PgPool) -> TestResult {
    let (seed, _execution) = live_seed(&pool).await;
    let input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        assignments, 0,
        "dispatch_next does not stamp before first claim"
    );

    let now = start();
    let reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$2,$3,true,$2,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=excluded.weekly_used_permille,
           weekly_resets_at=excluded.weekly_resets_at,
           weekly_observed_at=excluded.weekly_observed_at,
           weekly_reserve_active=excluded.weekly_reserve_active,
           weekly_reserve_resets_at=excluded.weekly_reserve_resets_at,
           updated_at=clock_timestamp()",
    )
    .bind(&seed.conversation_id)
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;

    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await).await?;
    assert!(claimed.is_none(), "threshold race must block first claim");
    let (delivery, result, claimed_at, input_state, slot): (
        String,
        Value,
        Option<DateTime<Utc>>,
        String,
        String,
    ) = sqlx::query_as(
        "select c.delivery_state, c.result, c.dispatch_claimed_at, i.state, q.run_slot
           from commands c join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=c.conversation_id
          where c.id=$1 and i.id=$2",
    )
    .bind(command_id)
    .bind(input.input_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(delivery, "held");
    assert_eq!(input_state, "queued");
    assert_eq!(slot, "free");
    assert!(claimed_at.is_none());
    assert_eq!(result["reason"], "quota_hold");
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(has_weekly(&holds, "claude", "owner"));
    assert!(
        !holds
            .iter()
            .any(|hold| matches!(hold, canterlot_hub::model::HoldReason::NoLiveExecution)),
        "a quota deferral must not add NoLiveExecution: {holds:?}"
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 0, "blocked claim must not stamp an assignment");

    // Резерв вышел: сверка снимает удержание, тот же ввод уходит следующей попыткой.
    sqlx::query(
        "update provider_limits
            set weekly_reserve_active=false, weekly_reserve_resets_at=null,
                weekly_used_permille=100, weekly_low_count=0, weekly_low_at=null
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let released = crunch::reconcile_after_report_in_tx(
        &mut tx,
        seed.owner_id,
        &[],
        now + TimeDelta::seconds(1),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(released.contains(&seed.conversation_id));
    assert!(!has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));

    let (retry_command, retry_attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(retry_command, command_id);
    assert_eq!(retry_attempt, 2);
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("released input is claimed");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, String, String, String, i32, bool) = sqlx::query_as(
        "select q.target_kind, q.subscription, q.account, q.physical_account, q.sent_model,
                q.dispatch_attempt, c.dispatch_claimed_at is not null
           from quota_dispatch_assignments q
           join commands c on c.id=q.command_id
          where q.command_id=$1 and q.dispatch_attempt=$2",
    )
    .bind(command_id)
    .bind(retry_attempt)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        assignment,
        (
            "pair".into(),
            "claude".into(),
            "owner".into(),
            "owner".into(),
            "synthetic-small".into(),
            2,
            true
        )
    );
    let replay = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("claimed command remains replayable");
    assert!(!replay.newly_claimed);
    let count: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        count, 1,
        "exact claim replay keeps one immutable assignment"
    );
    Ok(())
}

/// Уже захваченная старая попытка без назначения не получает задним числом печать.
async fn preclaimed_unstamped_attempt_is_not_stamped(pool: PgPool) -> TestResult {
    let (seed, execution) = live_seed(&pool).await;
    let input = submit(&pool, &seed).await;
    let (command_id, _) = dispatch(&pool, seed.conversation_id).await;
    sqlx::query("update commands set dispatch_claimed_at=clock_timestamp() where id=$1")
        .bind(command_id)
        .execute(&pool)
        .await?;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("already claimed row stays with outbox");
    assert!(!claimed.newly_claimed);
    let count: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 0);
    assert_eq!(claimed.row.execution_id, Some(execution.execution_id));
    assert_eq!(claimed.row.conversation_id, Some(seed.conversation_id));
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "dispatched");
    Ok(())
}

/// Ручное разрешение резерва типизировано эпизодом; смена привязки A→B→A закрывает
/// старый эпизод, отзывает grant и не принимает старый голый срок как новое разрешение.
async fn active_override_episode_binding_switch_and_threshold(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let go = "opencode-go/deepseek-v4.1-flash";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![
            harness("synthetic", "claude", "owner", &["synthetic-small"]),
            harness("opencode", "opencode", "owner", &[go]),
            harness("codex", "codex", "owner", &["gpt-6.1"]),
        ],
    )
    .await;
    sqlx::query(
        "update conversations
            set harness='opencode', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(go)
    .execute(&pool)
    .await?;
    let execution =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7()).await?;
    }

    let now = start();
    let reset = now + TimeDelta::days(3);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('opencode','owner',960,$2,$3,true,$2,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$2,weekly_observed_at=$3,
           weekly_reserve_active=true,weekly_reserve_resets_at=$2,
           updated_at=clock_timestamp()",
    )
    .bind(&seed.conversation_id)
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "opencode",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "opencode",
        "owner"
    ));
    let (pair, episode_id): (String, Uuid) = sqlx::query_as(
        "select subscription, id from quota_episodes
          where owner_id=$1 and kind='weekly_reserve' and window_kind='weekly'
            and state='active'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(pair, "opencode");

    let mut tx = pool.begin().await?;
    let outcome = crunch::spend_reserve_for_episode_in_tx(
        &mut tx,
        seed.owner_id,
        seed.conversation_id,
        episode_id,
        now + TimeDelta::seconds(10),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(outcome, SpendOutcome::Continued);
    tx.commit().await?;
    assert!(!has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "opencode",
        "owner"
    ));
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_some());
    let opencode_pair = QuotaPair::new("opencode", "owner")?;
    let mut conn = pool.acquire().await?;
    let delivery =
        canterlot_hub::limits_exemption::next_resolved_in_tx(&mut *conn, seed.conversation_id)
            .await?
            .expect("resolved delivery");
    let binding = delivery.binding().cloned().expect("bound pair");
    assert!(matches!(
        validate_reserve_grant_in_tx(
            &mut conn,
            seed.owner_id,
            seed.conversation_id,
            &opencode_pair,
            &binding,
            now + TimeDelta::seconds(11),
        )
        .await?,
        GrantValidation::Active(_)
    ));
    drop(conn);

    let mut tx = pool.begin().await?;
    assert!(matches!(
        crunch::spend_reserve_for_episode_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            Uuid::now_v7(),
            now + TimeDelta::seconds(12),
            Uuid::now_v7(),
        )
        .await,
        Err(CrunchError::InvalidState)
    ));
    tx.rollback().await?;

    // Ввод с активным разрешением допускается и получает назначение пары A.
    let _input = submit(&pool, &seed).await;
    let (command, _) = dispatch(&pool, seed.conversation_id).await;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command).await)
        .await?
        .expect("active override allows first claim");
    assert!(claimed.newly_claimed);
    let target: String = sqlx::query_scalar(
        "select subscription from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command)
    .fetch_one(&pool)
    .await?;
    assert_eq!(target, "opencode");

    // Ручная привязка A→B→A: старый grant/эпизод не переживают смену.
    let key = BindingKey::new(
        seed.machine_id,
        "opencode",
        ProviderGroup::Prefix("opencode-go".into()),
    )?;
    let target_b = BindingTarget::Pair(QuotaPair::new("codex", "owner")?);
    let mut tx = pool.begin().await?;
    set_override_in_tx(&mut tx, seed.owner_id, &key, &target_b, 0).await?;
    let changed = crunch::reconcile_binding_change_in_tx(
        &mut tx,
        seed.owner_id,
        &key,
        now + TimeDelta::seconds(20),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(changed.contains(&seed.conversation_id));
    let active_grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(seed.owner_id)
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active_grants, 0, "binding switch revokes the old grant");
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_none(), "old override does not transfer");
    let episode_state: String = sqlx::query_scalar("select state from quota_episodes where id=$1")
        .bind(episode_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(episode_state, "closed");

    let mut tx = pool.begin().await?;
    reset_override_in_tx(&mut tx, seed.owner_id, &key, 1).await?;
    crunch::reconcile_binding_change_in_tx(
        &mut tx,
        seed.owner_id,
        &key,
        now + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "opencode",
        "owner"
    ));

    // Старый голый срок после смены и возврата не выдаёт разрешение заново.
    let mut tx = pool.begin().await?;
    assert!(matches!(
        crunch::spend_reserve_for_episode_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            episode_id,
            now + TimeDelta::seconds(31),
            Uuid::now_v7(),
        )
        .await,
        Err(CrunchError::InvalidState)
    ));
    tx.rollback().await?;
    sqlx::query("update conversations set reserve_override_until=$2 where id=$1")
        .bind(seed.conversation_id)
        .bind(reset)
        .execute(&pool)
        .await?;
    sqlx::query("update queue_state set hold_reasons='[]'::jsonb where conversation_id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    let outcome = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|reason| matches!(reason, BlockReason::Held(holds) if has_weekly(holds, "opencode", "owner")))),
        "bare legacy timestamp must not authorize a post-switch grant: {outcome:?}"
    );
    Ok(())
}

/// Настоящий SJ `LimitReached` от Pi для замороженной выдачи: пара берётся из
/// назначения (`codex/work`), текстовый отказ не пишет чисел в общий снимок.
async fn real_sj_pi_limit_reached_uses_assignment_pair(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness("pi", "pi", "work", &[model, "kimi-coding/k3"])],
    )
    .await;
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(model)
    .execute(&pool)
    .await?;
    let execution =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7()).await?;
    }
    let _input = submit(&pool, &seed).await;
    let (command_id, _) = dispatch(&pool, seed.conversation_id).await;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("dispatch is claimable");
    assert!(claimed.newly_claimed);
    let assignment_pair: (String, String) = sqlx::query_as(
        "select subscription, account from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment_pair, ("codex".into(), "work".into()));

    let now = start();
    let reset = now + TimeDelta::hours(2);
    let journal = Uuid::now_v7();
    let records = vec![
        JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(Body::JournalOpened(JournalOpened {
                    execution_id: execution.execution_id.to_string(),
                    generation: execution.generation as u64,
                    supervisor_protocol_version: 1,
                })),
            }),
        },
        JournalRecord {
            seq: 2,
            body: Some(RecordBody {
                body: Some(Body::LimitReached(LimitReached {
                    execution_id: execution.execution_id.to_string(),
                    provider: "pi".into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: reset.timestamp_millis() as u64,
                    input_command_id: command_id.to_string(),
                    account: "work".into(),
                    model: String::new(),
                })),
            }),
        },
    ];
    let ingest = Ingest::new(pool.clone());
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &JournalRecords {
                    journal_id: journal.to_string(),
                    records,
                },
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(has_quota(&holds, "codex", "work", "five_hour"), "{holds:?}");
    assert!(!has_quota(&holds, "pi", "work", "five_hour"));
    let wake: (String, String) = sqlx::query_as(
        "select payload->>'provider', payload->>'account' from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake, ("codex".into(), "work".into()));
    let recheck: (String, String, String) = sqlx::query_as(
        "select r.subscription, r.account, e.kind
           from quota_wake_rechecks r
           join quota_episodes e on e.id=r.episode_id
          where r.conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(recheck, ("codex".into(), "work".into(), "quota".into()));
    let readings: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider in ('pi','codex','kimi')",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(readings, 0, "a text-only Pi error must not write numbers");

    // Подмена физической метки после выдачи делает поздний факт устаревшим без побочных
    // эффектов на новую учётную запись.
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness("pi", "pi", "other", &[model, "kimi-coding/k3"])],
    )
    .await;
    let mut tx = pool.begin().await?;
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        seed.owner_id,
        &ExecutionRef {
            execution_id: execution.execution_id,
            conversation_id: seed.conversation_id,
            machine_id: seed.machine_id,
        },
        &LimitReached {
            execution_id: execution.execution_id.to_string(),
            provider: "pi".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: reset.timestamp_millis() as u64,
            input_command_id: command_id.to_string(),
            account: "other".into(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(effect, limits::LimitReachedEffect::Stale);
    Ok(())
}

/// Недельный резерв применяется по разрешённой паре (включая Pi `openai-codex`),
/// не создаёт неделю Kimi, а смена порога отзывает ручное разрешение и возвращает hold.
async fn weekly_reserve_pair_resolution_and_threshold_invalidation(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness("pi", "pi", "owner", &[model, "kimi-coding/k3"])],
    )
    .await;
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(model)
    .execute(&pool)
    .await?;
    let kimiconv = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='kimi-coding/k3', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(kimiconv)
    .execute(&pool)
    .await?;
    let plain = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='synthetic', model='synthetic-small', effort='low', crunch_enabled=false
          where id=$1",
    )
    .bind(plain)
    .execute(&pool)
    .await?;

    let now = start();
    let reset = now + TimeDelta::days(3);
    let mut tx = pool.begin().await?;
    limits::record_observation_in_tx(
        &mut tx,
        seed.owner_id,
        &Observation {
            provider: "codex".into(),
            account: "owner".into(),
            window: Window::Weekly,
            used_permille: 960,
            resets_at: Some(reset),
            observed_at: now,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: seed.machine_id,
            execution_id: None,
        },
        now,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "codex",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "codex",
        "owner"
    ));
    assert!(!has_weekly(
        &queue_holds(&pool, kimiconv).await,
        "kimi",
        "owner"
    ));
    assert!(!has_weekly(
        &queue_holds(&pool, plain).await,
        "codex",
        "owner"
    ));

    // Kimi не получает вымышленную неделю даже при попытке правила.
    let mut tx = pool.begin().await?;
    let effect = crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "kimi",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    assert!(effect.entered.is_empty());
    tx.commit().await?;
    let weekly_kimi: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where subscription='kimi' and kind='weekly_reserve'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(weekly_kimi, 0);

    // Ручное разрешение для Pi openai-codex привязано к паре codex/owner и эпизоду.
    let episode_id: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='codex' and kind='weekly_reserve'
            and state='active'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_episode_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            episode_id,
            now + TimeDelta::seconds(5),
            Uuid::now_v7(),
        )
        .await?,
        SpendOutcome::Continued
    );
    tx.commit().await?;
    assert!(!has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "codex",
        "owner"
    ));

    // Смена порога отзывает разрешение и заново ставит удержание.
    let mut tx = pool.begin().await?;
    limit_settings::save_in_tx(
        &mut tx,
        seed.owner_id,
        &LimitsConfig::default(),
        Some(LimitSettings {
            warn_remaining_pct: 20,
            danger_remaining_pct: 5,
            reserve_remaining_pct: 20,
        }),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "codex",
        "owner"
    ));
    let active_grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(seed.owner_id)
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active_grants, 0);
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_none());
    Ok(())
}

/// Пробуждение по назначенной паре снимает удержание только после проверки эпизода и
/// привязки; смена окна делает старое пробуждение устаревшим без лишнего хода.
async fn assigned_wake_checks_episode_and_rollover_cancels_stale(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness(
            "synthetic",
            "claude",
            "owner",
            &["synthetic-small"],
        )],
    )
    .await;
    sqlx::query(
        "update conversations
            set harness='synthetic', model='synthetic-small', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .execute(&pool)
    .await?;
    let execution =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7()).await?;
    }
    let _input = submit(&pool, &seed).await;
    let (command_id, _) = dispatch(&pool, seed.conversation_id).await;
    outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("first claim");
    let now = start();
    let reset = now + TimeDelta::hours(1);
    let fact = LimitReached {
        execution_id: execution.execution_id.to_string(),
        provider: "claude".into(),
        window: LimitWindow::FiveHour as i32,
        resets_at_ms: reset.timestamp_millis() as u64,
        input_command_id: command_id.to_string(),
        account: "owner".into(),
        model: String::new(),
    };
    let run = ExecutionRef {
        execution_id: execution.execution_id,
        conversation_id: seed.conversation_id,
        machine_id: seed.machine_id,
    };
    let mut tx = pool.begin().await?;
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        seed.owner_id,
        &run,
        &fact,
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(effect, limits::LimitReachedEffect::Held { .. }));
    tx.commit().await?;
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(has_quota(&holds, "claude", "owner", "five_hour"));
    let job: (Uuid, Value) = sqlx::query_as(
        "select id, payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    let recheck: i64 =
        sqlx::query_scalar("select count(*) from quota_wake_rechecks where job_id=$1")
            .bind(job.0)
            .fetch_one(&pool)
            .await?;
    assert_eq!(recheck, 1);

    // Новое окно закрывает старый эпизод: старое пробуждение не возобновляет ход.
    let mut tx = pool.begin().await?;
    quota_store::ensure_active_episode_in_tx(
        &mut tx,
        seed.owner_id,
        &QuotaPair::new("claude", "owner")?,
        EpisodeKind::Quota,
        Window::FiveHour,
        Some(reset + TimeDelta::hours(5)),
        now + TimeDelta::minutes(1),
    )
    .await?;
    tx.commit().await?;
    let mut tx = pool.begin().await?;
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &canterlot_hub::scheduler::ClaimedJob {
            id: job.0,
            kind: canterlot_hub::scheduler::JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(seed.conversation_id),
            run_at: reset + TimeDelta::seconds(20),
            payload: job.1,
            attempts: 0,
        },
        &LimitsConfig::default(),
        reset + TimeDelta::seconds(60),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(outcome, crunch::JobOutcome::Cancelled("stale_episode"));
    assert!(!has_quota(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner",
        "five_hour"
    ));
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_inputs, 0, "stale timer must not add a model turn");
    Ok(())
}

/// Настоящие случаи на шаблоне базы хаба с откатом снимка перед каждым.
/// Запуск/возобновление и выдача с негодной ожидающей сменой используют разрешённую
/// пару и подтверждённую модель; удержание резерва ставится на effective-пару.
async fn launch_and_pending_invalid_fallback_use_resolved_pair(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let codex_model = "openai-codex/gpt-6.1-sol";
    let go = "opencode-go/deepseek-v4.1-flash";
    let api = "anthropic/claude-opus-4-8";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![
            harness("pi", "pi", "work", &[codex_model, "kimi-coding/k3"]),
            harness("opencode", "opencode", "owner", &[go]),
        ],
    )
    .await;
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(codex_model)
    .execute(&pool)
    .await?;
    let now = start();
    let reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','work',960,$2,$3,true,$2,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$2,weekly_observed_at=$3,
           weekly_reserve_active=true,weekly_reserve_resets_at=$2,
           updated_at=clock_timestamp()",
    )
    .bind(&seed.conversation_id)
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let started =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(has_weekly(&holds, "codex", "work"));
    assert!(!has_weekly(&holds, "pi", "work"));
    let started_state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(started.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(started_state, "created");

    // Негодная ожидающая смена отбрасывается, решение — по подтверждённой модели Go.
    let other = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![
            harness("pi", "pi", "work", &[codex_model, "kimi-coding/k3"]),
            harness("opencode", "opencode", "owner", &[go]),
        ],
    )
    .await;
    // Отдельный отчёт с моделями через обычный помощник невозможен без структур моделей;
    // выставляем каталог машинного харнесса напрямую в синтетическом сценарии.
    sqlx::query(
        "update machine_harnesses set models=$2
          where machine_id=$1 and harness='opencode'",
    )
    .bind(seed.machine_id)
    .bind(serde_json::json!([
        {"id": go, "title": "Go", "efforts": ["low", "high"]},
        {"id": api, "title": "API", "efforts": ["low"]}
    ]))
    .execute(&pool)
    .await?;
    sqlx::query(
        "update conversations
            set harness='opencode', model=$2, effort='high', crunch_enabled=true,
                pending_settings=$3
          where id=$1",
    )
    .bind(other)
    .bind(go)
    .bind(serde_json::json!({"model": api}))
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('opencode','owner',960,$2,$3,true,$2,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$2,weekly_observed_at=$3,
           weekly_reserve_active=true,weekly_reserve_resets_at=$2,
           updated_at=clock_timestamp()",
    )
    .bind(other)
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let execution = executions::start(&pool, seed.owner_id, other, Uuid::now_v7()).await?;
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7()).await?;
    }
    let _input = submit(
        &pool,
        &Seed {
            owner_id: seed.owner_id,
            machine_id: seed.machine_id,
            conversation_id: other,
        },
    )
    .await;
    let outcome = dispatch_next(&pool, other, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|reason| matches!(reason, BlockReason::Held(holds) if has_weekly(holds, "opencode", "owner")))),
        "{outcome:?}"
    );
    let pending: Value =
        sqlx::query_scalar("select pending_settings from conversations where id=$1")
            .bind(other)
            .fetch_one(&pool)
            .await?;
    assert!(pending.get("model").is_none(), "{pending}");
    let model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(other)
        .fetch_one(&pool)
        .await?;
    assert_eq!(model.as_str(), go);
    Ok(())
}

#[tokio::test]
async fn quota_lifecycle_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        reserve_race_blocks_before_claim_and_retry_stamps_new_attempt,
        preclaimed_unstamped_attempt_is_not_stamped,
        active_override_episode_binding_switch_and_threshold,
        real_sj_pi_limit_reached_uses_assignment_pair,
        weekly_reserve_pair_resolution_and_threshold_invalidation,
        assigned_wake_checks_episode_and_rollover_cancels_stale,
        launch_and_pending_invalid_fallback_use_resolved_pair,
    );
}
