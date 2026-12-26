//! Сквозные сценарии жизненного цикла общей квоты: первый захват outbox, резерв,
//! ручное разрешение, смена привязки A→B→A, настоящий SJ-факт предела и пробуждение.

use std::sync::atomic::{AtomicBool, Ordering};

use canterlot_hub::{
    blocks::ExecutionRef,
    config::LimitsConfig,
    conversations::{self, SettingsPatch},
    crunch::{self, CrunchError, SpendOutcome},
    delivery::{
        ContentBlock, SubmitInput,
        dispatch::{BlockReason, DispatchOutcome, GateInputs, dispatch_next},
        receipts::{self, InputReceipt},
        submit_input,
    },
    executions,
    ingest::{Ingest, IngestError, IngestOutcome, JournalKind},
    limit_settings::{self, LimitSettings},
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    machine_info, outbox,
    quota_identity::{BindingKey, BindingTarget, ProviderGroup, QuotaPair},
    quota_store::{
        self, EpisodeKind, GrantValidation, reset_override_in_tx, set_override_in_tx,
        validate_reserve_grant_in_tx,
    },
    scheduler::{ClaimedJob, JobKind},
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

use crate::support::{
    cases::{Snapshot, restore, run_cases},
    locks::{assert_free, finishes_without_waiting, pid, waiting_behind},
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn start() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap()
}

async fn persisted_time(pool: &PgPool, conversation: Uuid) -> DateTime<Utc> {
    let at: DateTime<Utc> = sqlx::query_scalar("select created_at from conversations where id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
        .unwrap();
    DateTime::from_timestamp_millis(at.timestamp_millis()).unwrap()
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

async fn report(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harnesses: Vec<HarnessInfo>,
) -> Vec<Uuid> {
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
    machine_info::apply_report_with_capabilities(pool, owner, machine, &report, &[], Uuid::now_v7())
        .await
        .unwrap()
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

async fn prepare_pi_machine(pool: &PgPool, owner: Uuid, machine: Uuid, models: &[&str]) {
    report(
        pool,
        owner,
        machine,
        vec![harness("pi", "pi", "owner", models)],
    )
    .await;
    let listed: Vec<Value> = models
        .iter()
        .map(|id| serde_json::json!({"id": id, "title": id, "efforts": ["low", "high"]}))
        .collect();
    sqlx::query(
        "update machine_harnesses
            set settings_midsession=true, settings_midsession_effort=true, models=$2
          where machine_id=$1 and harness='pi'",
    )
    .bind(machine)
    .bind(Value::Array(listed))
    .execute(pool)
    .await
    .unwrap();
}

async fn set_pi_model(pool: &PgPool, conversation: Uuid, model: &str) {
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(conversation)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
}

async fn start_live(pool: &PgPool, owner: Uuid, conversation: Uuid) {
    let execution = executions::start(pool, owner, conversation, Uuid::now_v7())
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
}

async fn set_active_weekly_reserve(
    pool: &PgPool,
    provider: &str,
    account: &str,
    used: i32,
    reset: DateTime<Utc>,
    now: DateTime<Utc>,
) {
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values($1,$2,$3,$4,$5,true,$4,$5)
         on conflict(provider,account) do update set
           weekly_used_permille=excluded.weekly_used_permille,
           weekly_resets_at=excluded.weekly_resets_at,
           weekly_observed_at=excluded.weekly_observed_at,
           weekly_reserve_active=true,
           weekly_reserve_resets_at=excluded.weekly_reserve_resets_at,
           weekly_low_count=0, weekly_low_at=null,
           updated_at=excluded.updated_at",
    )
    .bind(provider)
    .bind(account)
    .bind(used)
    .bind(reset)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn observe_weekly(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    provider: &str,
    account: &str,
    used: u16,
    reset: DateTime<Utc>,
    at: DateTime<Utc>,
) {
    let mut tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: provider.into(),
            account: account.into(),
            window: Window::Weekly,
            used_permille: used,
            resets_at: Some(reset),
            observed_at: at,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        at,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn reserve_proof_for(
    pool: &PgPool,
    owner: Uuid,
    conversation: Uuid,
) -> canterlot_hub::crunch::ReserveHoldProof {
    let mut conn = pool.acquire().await.unwrap();
    crunch::reserve_hold_proof_in_tx(&mut conn, owner, conversation)
        .await
        .unwrap()
        .expect("reserve proof")
}

async fn spend_proof(
    pool: &PgPool,
    owner: Uuid,
    conversation: Uuid,
    proof: &canterlot_hub::crunch::ReserveHoldProof,
    now: DateTime<Utc>,
) -> SpendOutcome {
    let mut tx = pool.begin().await.unwrap();
    let outcome = crunch::spend_reserve_for_hold_in_tx(
        &mut tx,
        owner,
        conversation,
        proof,
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome
}

async fn active_grant_id(pool: &PgPool, owner: Uuid, conversation: Uuid) -> Option<Uuid> {
    sqlx::query_scalar(
        "select id from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(owner)
    .bind(conversation)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn run_weekly_rule(
    pool: &PgPool,
    owner: Uuid,
    provider: &str,
    account: &str,
    now: DateTime<Utc>,
) -> crunch::WeeklyEffect {
    let mut tx = pool.begin().await.unwrap();
    let effect = crunch::apply_weekly_rule_in_tx(
        &mut tx,
        owner,
        provider,
        account,
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    effect
}

fn weekly_reset(
    holds: &[canterlot_hub::model::HoldReason],
    provider: &str,
    account: &str,
) -> Option<Option<DateTime<Utc>>> {
    holds.iter().find_map(|hold| match hold {
        canterlot_hub::model::HoldReason::WeeklyReserve {
            provider: p,
            account: a,
            resets_at,
        } if p == provider && a == account => Some(*resets_at),
        _ => None,
    })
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
         values('claude','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=excluded.weekly_used_permille,
           weekly_resets_at=excluded.weekly_resets_at,
           weekly_observed_at=excluded.weekly_observed_at,
           weekly_reserve_active=excluded.weekly_reserve_active,
           weekly_reserve_resets_at=excluded.weekly_reserve_resets_at,
           updated_at=clock_timestamp()",
    )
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
    let codex_model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![
            harness("synthetic", "claude", "owner", &["synthetic-small"]),
            harness("pi", "pi", "owner", &[codex_model]),
            harness("opencode", "opencode", "owner", &[go]),
            harness("codex", "codex", "owner", &["gpt-6.1"]),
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
    let execution =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7()).await?;
    }
    // Сосед на нативном Codex делит ту же пару codex/owner, но свой ключ.
    let sibling = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='codex', model='gpt-6.1', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(sibling)
    .execute(&pool)
    .await?;
    let sibling_execution =
        executions::start(&pool, seed.owner_id, sibling, Uuid::now_v7()).await?;
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(
            &pool,
            sibling_execution.execution_id,
            state,
            None,
            Uuid::now_v7(),
        )
        .await?;
    }

    let now = start();
    let reset = now + TimeDelta::days(3);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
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
    assert!(has_weekly(
        &queue_holds(&pool, sibling).await,
        "codex",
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
    assert_eq!(pair, "codex");
    let mut conn = pool.acquire().await?;
    let main_proof =
        crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, seed.conversation_id)
            .await?
            .expect("main reserve proof");
    let sibling_proof = crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, sibling)
        .await?
        .expect("sibling reserve proof");
    drop(conn);
    assert_eq!(main_proof.episode_id, episode_id);
    assert_eq!(sibling_proof.episode_id, episode_id);

    let mut tx = pool.begin().await?;
    let outcome = crunch::spend_reserve_for_hold_in_tx(
        &mut tx,
        seed.owner_id,
        seed.conversation_id,
        &main_proof,
        now + TimeDelta::seconds(10),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(outcome, SpendOutcome::Continued);
    tx.commit().await?;
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            sibling,
            &sibling_proof,
            now + TimeDelta::seconds(11),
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
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_some());

    // Независимое удержание и пробуждение соседа на той же паре.
    let pause_reset = now + TimeDelta::hours(2);
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(sibling)
        .bind(serde_json::json!([{
            "reason": "limit_reached",
            "provider": "codex",
            "window": "five_hour",
            "resets_at": pause_reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }]))
        .execute(&pool)
        .await?;
    assert_eq!(
        crunch::resume_at_reset(
            &pool,
            seed.owner_id,
            sibling,
            "sibling-auto",
            &LimitsConfig::default(),
            now + TimeDelta::seconds(12),
            Uuid::now_v7(),
        )
        .await?,
        crunch::ResumeAtResetOutcome::Armed
    );
    assert!(has_quota(
        &queue_holds(&pool, sibling).await,
        "codex",
        "owner",
        "five_hour"
    ));
    let sibling_wake: (Uuid, String) = sqlx::query_as(
        "select id, state from scheduled_jobs
          where conversation_id=$1 and kind='wake' and payload->>'hold_key' like 'quota:%'",
    )
    .bind(sibling)
    .fetch_one(&pool)
    .await?;
    assert_eq!(sibling_wake.1, "pending");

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
    assert_eq!(target, "codex");

    // Ручная привязка A→B→A: старый grant/намерение основного разговора не
    // переживают смену, а сосед на другой ключевой группе сохраняет своё.
    let key = BindingKey::new(
        seed.machine_id,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let target_b = BindingTarget::Pair(QuotaPair::new("opencode", "owner")?);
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
    assert!(!changed.contains(&sibling));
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
    assert_eq!(
        episode_state, "active",
        "shared pair episode is not closed by one key edit"
    );
    let sibling_grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(seed.owner_id)
    .bind(sibling)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        sibling_grants, 1,
        "sibling grant on shared pair is retained"
    );
    let mut conn = pool.acquire().await?;
    let sibling_delivery = canterlot_hub::limits_exemption::next_resolved_in_tx(&mut conn, sibling)
        .await?
        .expect("sibling delivery");
    let sibling_binding = sibling_delivery
        .binding()
        .cloned()
        .expect("sibling binding");
    let sibling_pair = sibling_delivery.pair().cloned().expect("sibling pair");
    assert!(matches!(
        validate_reserve_grant_in_tx(
            &mut conn,
            seed.owner_id,
            sibling,
            &sibling_pair,
            &sibling_binding,
            now + TimeDelta::seconds(21),
        )
        .await?,
        GrantValidation::Active(_)
    ));
    drop(conn);
    assert!(has_quota(
        &queue_holds(&pool, sibling).await,
        "codex",
        "owner",
        "five_hour"
    ));
    let sibling_wake_state: String =
        sqlx::query_scalar("select state from scheduled_jobs where id=$1")
            .bind(sibling_wake.0)
            .fetch_one(&pool)
            .await?;
    assert_eq!(sibling_wake_state, "pending", "sibling wake is retained");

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
        "codex",
        "owner"
    ));

    // Старое показанное доказательство после смены и возврата не выдаёт разрешение,
    // даже когда общий UUID эпизода всё ещё активен.
    let mut tx = pool.begin().await?;
    assert!(matches!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            &main_proof,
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
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|reason| matches!(reason, BlockReason::Held(holds) if has_weekly(holds, "codex", "owner")))),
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
         values('codex','work',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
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
         values('opencode','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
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

/// Голый срок без истории не разрешает захват; типизированное разрешение на
/// ожидающую модель переживает её подтверждение и первый захват выдачи.
async fn bare_timestamp_never_authorizes_and_pending_proof_survives_promotion(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness(
            "synthetic",
            "claude",
            "owner",
            &["synthetic-small", "synthetic-large"],
        )],
    )
    .await;
    sqlx::query(
        "update machine_harnesses set models=$2, settings_midsession=true,
                settings_midsession_effort=true
          where machine_id=$1 and harness='synthetic'",
    )
    .bind(seed.machine_id)
    .bind(serde_json::json!([
        {"id": "synthetic-small", "title": "Small", "efforts": ["low", "high"]},
        {"id": "synthetic-large", "title": "Large", "efforts": ["low", "high"]}
    ]))
    .execute(&pool)
    .await?;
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
    let now = start();
    let reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    // Голый срок без единого grant в истории не даёт обойти резерв на захвате.
    sqlx::query("update conversations set reserve_override_until=$2 where id=$1")
        .bind(seed.conversation_id)
        .bind(reset)
        .execute(&pool)
        .await?;
    let _input = submit(&pool, &seed).await;
    let outcome = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|reason| matches!(reason, BlockReason::Held(holds) if has_weekly(holds, "claude", "owner")))),
        "bare timestamp without grant history must not authorize: {outcome:?}"
    );

    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "pending-large",
        SettingsPatch {
            model: Some("synthetic-large".into()),
            effort: None,
            permission_mode: None,
            instruction_profile: None,
        },
        Uuid::now_v7(),
    )
    .await?;
    let mut conn = pool.acquire().await?;
    let proof = crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, seed.conversation_id)
        .await?
        .expect("reserve proof for pending model");
    assert!(proof.pending);
    assert_eq!(proof.effective_model, "synthetic-large");
    drop(conn);
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(10),
            Uuid::now_v7(),
        )
        .await?,
        SpendOutcome::Continued
    );
    tx.commit().await?;

    let (command, _) = dispatch(&pool, seed.conversation_id).await;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command).await)
        .await?
        .expect("typed proof on pending model allows first claim");
    assert!(claimed.newly_claimed);
    let mut tx = pool.begin().await?;
    conversations::promote_settings_in_tx(&mut tx, command, Uuid::now_v7()).await?;
    tx.commit().await?;
    let model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(seed.conversation_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(model, "synthetic-large");
    let pending_model: bool =
        sqlx::query_scalar("select pending_settings ? 'model' from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(!pending_model);
    let mut conn = pool.acquire().await?;
    let delivery =
        canterlot_hub::limits_exemption::next_resolved_in_tx(&mut conn, seed.conversation_id)
            .await?
            .expect("delivery after promotion");
    let binding = delivery
        .binding()
        .cloned()
        .expect("binding after promotion");
    let pair = delivery.pair().cloned().expect("pair after promotion");
    assert!(matches!(
        validate_reserve_grant_in_tx(
            &mut conn,
            seed.owner_id,
            seed.conversation_id,
            &pair,
            &binding,
            now + TimeDelta::seconds(20),
        )
        .await?,
        GrantValidation::Active(_)
    ));
    Ok(())
}

/// Смена порога внутри гистерезиса отзывает разрешение и ротирует доказательство;
/// выход и повторный вход в резерв с тем же сроком тоже.
async fn threshold_hysteresis_and_exit_reentry_rotate_proof(pool: PgPool) -> TestResult {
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
    let other = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    for id in [seed.conversation_id, other] {
        sqlx::query(
            "update conversations
                set harness='synthetic', model='synthetic-small', effort='low', crunch_enabled=true
              where id=$1",
        )
        .bind(id)
        .execute(&pool)
        .await?;
    }
    let now = start();
    let reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',955,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=955,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));
    assert!(has_weekly(
        &queue_holds(&pool, other).await,
        "claude",
        "owner"
    ));
    let episode_id: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='claude' and account='owner'
            and kind='weekly_reserve' and state='active'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    let mut conn = pool.acquire().await?;
    let spent_proof =
        crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, seed.conversation_id)
            .await?
            .expect("spent proof");
    let kept_proof = crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, other)
        .await?
        .expect("kept proof");
    drop(conn);
    assert_eq!(spent_proof.episode_id, episode_id);
    assert_eq!(kept_proof.episode_id, episode_id);
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            &spent_proof,
            now + TimeDelta::seconds(5),
            Uuid::now_v7(),
        )
        .await?,
        SpendOutcome::Continued
    );
    tx.commit().await?;
    assert!(!has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));

    // 5% -> 4%: порог 960, выход 940, расход 955 остаётся в гистерезисе.
    let mut tx = pool.begin().await?;
    limit_settings::save_in_tx(
        &mut tx,
        seed.owner_id,
        &LimitsConfig::default(),
        Some(LimitSettings {
            warn_remaining_pct: 20,
            danger_remaining_pct: 5,
            reserve_remaining_pct: 4,
        }),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let active: bool = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits
          where provider='claude' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(active, "hysteresis keeps reserve active");
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));
    assert!(has_weekly(
        &queue_holds(&pool, other).await,
        "claude",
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
    for (id, proof) in [(seed.conversation_id, &spent_proof), (other, &kept_proof)] {
        let mut tx = pool.begin().await?;
        assert!(
            matches!(
                crunch::spend_reserve_for_hold_in_tx(
                    &mut tx,
                    seed.owner_id,
                    id,
                    proof,
                    now + TimeDelta::seconds(20),
                    Uuid::now_v7(),
                )
                .await,
                Err(CrunchError::InvalidState)
            ),
            "threshold change must stale the shown token for {id}"
        );
        tx.rollback().await?;
    }
    let episode_after: String = sqlx::query_scalar("select state from quota_episodes where id=$1")
        .bind(episode_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(episode_after, "active", "shared episode UUID is unchanged");

    // Выход из резерва и повторный вход с прежним сроком сброса.
    let mut conn = pool.acquire().await?;
    let reentry_proof = crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, other)
        .await?
        .expect("proof before exit");
    drop(conn);
    sqlx::query("update provider_limits set weekly_used_permille=100, weekly_low_count=2 where provider='claude' and account='owner'")
        .execute(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(!has_weekly(
        &queue_holds(&pool, other).await,
        "claude",
        "owner"
    ));
    sqlx::query(
        "update provider_limits
            set weekly_used_permille=955, weekly_reserve_active=true,
                weekly_reserve_resets_at=$1, weekly_resets_at=$1,
                weekly_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(reset)
    .bind(now + TimeDelta::seconds(31))
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now + TimeDelta::seconds(32),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, other).await,
        "claude",
        "owner"
    ));
    let mut tx = pool.begin().await?;
    assert!(matches!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            other,
            &reentry_proof,
            now + TimeDelta::seconds(33),
            Uuid::now_v7(),
        )
        .await,
        Err(CrunchError::InvalidState)
    ));
    tx.rollback().await?;
    Ok(())
}

/// Заблокированное проверенное недельное задание, пропущенное сверкой, после
/// A→outside→A не добавляет лишний ход.
async fn locked_verified_wake_skipped_by_reconcile_is_stale_after_aba(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let codex_model = "openai-codex/gpt-6.1-sol";
    let outside_model = "openai/gpt";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![
            harness(
                "pi",
                "pi",
                "owner",
                &[codex_model, outside_model, "kimi-coding/k3"],
            ),
            harness("codex", "codex", "owner", &["gpt-6.1"]),
        ],
    )
    .await;
    sqlx::query(
        "update machine_harnesses set settings_midsession=true,
                settings_midsession_effort=true, models=$2
          where machine_id=$1 and harness='pi'",
    )
    .bind(seed.machine_id)
    .bind(serde_json::json!([
        {"id": codex_model, "title": "Codex", "efforts": ["low", "high"]},
        {"id": outside_model, "title": "API", "efforts": ["low", "high"]},
        {"id": "kimi-coding/k3", "title": "Kimi", "efforts": ["low", "high"]}
    ]))
    .execute(&pool)
    .await?;
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(codex_model)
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
    let reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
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
    sqlx::query(
        "update conversations set resume_pending=true, resume_pending_until=$2 where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(reset)
    .execute(&pool)
    .await?;
    // Подтверждённый выход из резерва создаёт проверенное недельное пробуждение.
    sqlx::query("update provider_limits set weekly_used_permille=100, weekly_low_count=2 where provider='codex' and account='owner'")
        .execute(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "codex",
        "owner",
        &LimitsConfig::default(),
        now + TimeDelta::seconds(1),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let job: (Uuid, Value) = sqlx::query_as(
        "select id, payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key' = 'weekly:codex'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(job.1["verified"], true);
    // Задание уже захвачено планировщиком: сверка не ждёт его строку и пропускает.
    let mut blocker = pool.begin().await?;
    let locked: Uuid = sqlx::query_scalar("select id from scheduled_jobs where id=$1 for update")
        .bind(job.0)
        .fetch_one(&mut *blocker)
        .await?;
    assert_eq!(locked, job.0);
    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "aba-outside",
        SettingsPatch {
            model: Some(outside_model.into()),
            effort: None,
            permission_mode: None,
            instruction_profile: None,
        },
        Uuid::now_v7(),
    )
    .await?;
    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "aba-back",
        SettingsPatch {
            model: Some(codex_model.into()),
            effort: None,
            permission_mode: None,
            instruction_profile: None,
        },
        Uuid::now_v7(),
    )
    .await?;
    blocker.rollback().await?;
    let resume_pending: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        !resume_pending,
        "effective model change clears resume intent"
    );
    let mut tx = pool.begin().await?;
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: job.0,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(seed.conversation_id),
            run_at: now + TimeDelta::seconds(2),
            payload: job.1,
            attempts: 0,
        },
        &LimitsConfig::default(),
        now + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(outcome, crunch::JobOutcome::Cancelled("stale_epoch"));
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_inputs, 0, "stale verified wake must not add a turn");
    Ok(())
}

/// Устаревшее задание не снимает более новое удержание и не трогает вторую
/// независимую причину ожидания (недельную квоту рядом с резервом).
async fn stale_wake_keeps_other_reason_and_newer_hold(pool: PgPool) -> TestResult {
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
    let (command, _) = dispatch(&pool, seed.conversation_id).await;
    outbox::claim_for_send(&pool, &command_row(&pool, command).await)
        .await?
        .expect("first claim");
    let now = start();
    let week_reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(week_reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let reset_1 = now + TimeDelta::hours(1);
    let fact_1 = LimitReached {
        execution_id: execution.execution_id.to_string(),
        provider: "claude".into(),
        window: LimitWindow::Weekly as i32,
        resets_at_ms: reset_1.timestamp_millis() as u64,
        input_command_id: command.to_string(),
        account: "owner".into(),
        model: String::new(),
    };
    let run = ExecutionRef {
        execution_id: execution.execution_id,
        conversation_id: seed.conversation_id,
        machine_id: seed.machine_id,
    };
    let mut tx = pool.begin().await?;
    limits::on_limit_reached_in_tx(
        &mut tx,
        seed.owner_id,
        &run,
        &fact_1,
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(has_weekly(&holds, "claude", "owner"));
    assert!(has_quota(&holds, "claude", "owner", "weekly"));
    let old_job: (Uuid, Value) = sqlx::query_as(
        "select id, payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key' like 'quota:%'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    // Старое задание уже взято планировщиком, а лимит тем же разговорам пришёл
    // с более поздним сроком: появляется новое удержание и новое задание.
    let mut blocker = pool.begin().await?;
    let _: Uuid = sqlx::query_scalar("select id from scheduled_jobs where id=$1 for update")
        .bind(old_job.0)
        .fetch_one(&mut *blocker)
        .await?;
    let reset_2 = now + TimeDelta::hours(2);
    let fact_2 = LimitReached {
        resets_at_ms: reset_2.timestamp_millis() as u64,
        ..fact_1.clone()
    };
    let mut tx = pool.begin().await?;
    limits::on_limit_reached_in_tx(
        &mut tx,
        seed.owner_id,
        &run,
        &fact_2,
        &LimitsConfig::default(),
        now + TimeDelta::seconds(5),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    blocker.rollback().await?;
    let newer_wake: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key' like 'quota:%' and id <> $2",
    )
    .bind(seed.conversation_id)
    .bind(old_job.0)
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: old_job.0,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(seed.conversation_id),
            run_at: now,
            payload: old_job.1,
            attempts: 0,
        },
        &LimitsConfig::default(),
        now + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(outcome, crunch::JobOutcome::Cancelled("stale_epoch"));
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(has_weekly(&holds, "claude", "owner"));
    assert!(
        holds.iter().any(|hold| matches!(
            hold,
            canterlot_hub::model::HoldReason::QuotaExhausted { wake_at, .. } if *wake_at == reset_2
        )),
        "newer quota hold survives stale cleanup: {holds:?}"
    );
    // Устаревшая отмена по новому эпизоду снимает только причину квоты, не резерв.
    let mut tx = pool.begin().await?;
    quota_store::ensure_active_episode_in_tx(
        &mut tx,
        seed.owner_id,
        &QuotaPair::new("claude", "owner")?,
        EpisodeKind::Quota,
        Window::Weekly,
        Some(reset_2 + TimeDelta::days(7)),
        now + TimeDelta::seconds(31),
    )
    .await?;
    tx.commit().await?;
    let payload: Value = sqlx::query_scalar("select payload from scheduled_jobs where id=$1")
        .bind(newer_wake)
        .fetch_one(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: newer_wake,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(seed.conversation_id),
            run_at: now + TimeDelta::seconds(30),
            payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        now + TimeDelta::seconds(60),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(outcome, crunch::JobOutcome::Cancelled("stale_episode"));
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(!has_quota(&holds, "claude", "owner", "weekly"));
    assert!(
        has_weekly(&holds, "claude", "owner"),
        "independent reserve hold remains: {holds:?}"
    );
    Ok(())
}

/// Отчёт машины не трогает соседнюю машину с той же парой, чужие префиксы Pi и
/// переживает исчезновение/возврат последнего удалённого источника.
async fn machine_report_scopes_relabel_prefixes_and_remote_source(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let machine_1 = seed.machine_id;
    let machine_2 = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'second')")
        .bind(machine_2)
        .bind(seed.owner_id)
        .execute(&pool)
        .await?;
    let codex_model = "openai-codex/gpt-6.1-sol";
    let m1_harnesses = vec![
        harness("pi", "pi", "work", &["kimi-coding/k3", codex_model]),
        harness("codex", "codex", "owner", &["gpt-6.1"]),
    ];
    report(&pool, seed.owner_id, machine_1, m1_harnesses.clone()).await;
    report(
        &pool,
        seed.owner_id,
        machine_2,
        vec![harness(
            "pi",
            "pi",
            "work",
            &["kimi-coding/k3", codex_model],
        )],
    )
    .await;

    // M2 на той же паре pi/work: старое удержание и пробуждение Pi Kimi.
    let m2_conv = testkit::seed_conversation(&pool, seed.owner_id, machine_2).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='kimi-coding/k3', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(m2_conv)
    .execute(&pool)
    .await?;
    let m2_execution = executions::start(&pool, seed.owner_id, m2_conv, Uuid::now_v7()).await?;
    for state in [
        canterlot_hub::model::ExecutionState::Starting,
        canterlot_hub::model::ExecutionState::Running,
    ] {
        executions::set_state(
            &pool,
            m2_execution.execution_id,
            state,
            None,
            Uuid::now_v7(),
        )
        .await?;
    }
    let now = start();
    let reset = now + TimeDelta::hours(2);
    let mut tx = pool.begin().await?;
    limits::on_limit_reached_in_tx(
        &mut tx,
        seed.owner_id,
        &ExecutionRef {
            execution_id: m2_execution.execution_id,
            conversation_id: m2_conv,
            machine_id: machine_2,
        },
        &LimitReached {
            execution_id: m2_execution.execution_id.to_string(),
            provider: "pi".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: reset.timestamp_millis() as u64,
            input_command_id: String::new(),
            account: "work".into(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_quota(
        &queue_holds(&pool, m2_conv).await,
        "pi",
        "work",
        "five_hour"
    ));
    let m2_wake: (Uuid, String) = sqlx::query_as(
        "select id, state from scheduled_jobs
          where conversation_id=$1 and kind='wake' and payload->>'provider'='pi'",
    )
    .bind(m2_conv)
    .fetch_one(&pool)
    .await?;
    assert_eq!(m2_wake.1, "pending");

    // Переименование метки только M1 не трогает M2.
    report(
        &pool,
        seed.owner_id,
        machine_1,
        vec![
            harness("pi", "pi", "other", &["kimi-coding/k3", codex_model]),
            harness("codex", "codex", "owner", &["gpt-6.1"]),
        ],
    )
    .await;
    assert!(has_quota(
        &queue_holds(&pool, m2_conv).await,
        "pi",
        "work",
        "five_hour"
    ));
    let m2_wake_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(m2_wake.0)
        .fetch_one(&pool)
        .await?;
    assert_eq!(m2_wake_state, "pending");

    // Несвязанный новый префикс Pi на M2 не поднимает поколение Codex-ожидания.
    let m2_codex = testkit::seed_conversation(&pool, seed.owner_id, machine_2).await;
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(m2_codex)
    .bind(codex_model)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','work',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "codex",
        "work",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, m2_codex).await,
        "codex",
        "work"
    ));
    let codex_key = BindingKey::new(
        machine_2,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let generation_before: i64 = sqlx::query_scalar(
        "select coalesce((select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind=$4 and provider_group=$5), 0)",
    )
    .bind(seed.owner_id)
    .bind(codex_key.machine_id)
    .bind(&codex_key.harness)
    .bind(codex_key.group.kind())
    .bind(codex_key.group.value())
    .fetch_one(&pool)
    .await?;
    report(
        &pool,
        seed.owner_id,
        machine_2,
        vec![harness(
            "pi",
            "pi",
            "work",
            &["kimi-coding/k3", codex_model, "openai/y"],
        )],
    )
    .await;
    let generation_after: i64 = sqlx::query_scalar(
        "select coalesce((select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind=$4 and provider_group=$5), 0)",
    )
    .bind(seed.owner_id)
    .bind(codex_key.machine_id)
    .bind(&codex_key.harness)
    .bind(codex_key.group.kind())
    .bind(codex_key.group.value())
    .fetch_one(&pool)
    .await?;
    assert_eq!(generation_before, generation_after);
    assert!(has_weekly(
        &queue_holds(&pool, m2_codex).await,
        "codex",
        "work"
    ));
    assert!(has_quota(
        &queue_holds(&pool, m2_conv).await,
        "pi",
        "work",
        "five_hour"
    ));

    // Последний удалённый ручной источник codex/owner исчезает и возвращается:
    // старое разрешение M2 не воскресает, удержаний-сирот нет.
    let m2_manual = testkit::seed_conversation(&pool, seed.owner_id, machine_2).await;
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(m2_manual)
    .bind(codex_model)
    .execute(&pool)
    .await?;
    let manual_key = BindingKey::new(
        machine_2,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let manual_target = BindingTarget::Pair(QuotaPair::new("codex", "owner")?);
    let mut tx = pool.begin().await?;
    set_override_in_tx(&mut tx, seed.owner_id, &manual_key, &manual_target, 0).await?;
    crunch::reconcile_binding_change_in_tx(
        &mut tx,
        seed.owner_id,
        &manual_key,
        now + TimeDelta::seconds(10),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "codex",
        "owner",
        &LimitsConfig::default(),
        now + TimeDelta::seconds(11),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, m2_manual).await,
        "codex",
        "owner"
    ));
    let mut conn = pool.acquire().await?;
    let proof = crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, m2_manual)
        .await?
        .expect("manual target proof");
    drop(conn);
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            m2_manual,
            &proof,
            now + TimeDelta::seconds(12),
            Uuid::now_v7(),
        )
        .await?,
        SpendOutcome::Continued
    );
    tx.commit().await?;
    // Исчезновение codex/owner на M1: ручная цель M2 недоступна, grant отозван.
    report(
        &pool,
        seed.owner_id,
        machine_1,
        vec![harness(
            "pi",
            "pi",
            "other",
            &["kimi-coding/k3", codex_model, "openai/y"],
        )],
    )
    .await;
    let active_grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(seed.owner_id)
    .bind(m2_manual)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active_grants, 0);
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(m2_manual)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_none());
    sqlx::query("update provider_limits set weekly_reserve_active=false where provider='codex' and account='owner'")
        .execute(&pool)
        .await?;
    report(
        &pool,
        seed.owner_id,
        machine_1,
        vec![
            harness(
                "pi",
                "pi",
                "other",
                &["kimi-coding/k3", codex_model, "openai/y"],
            ),
            harness("codex", "codex", "owner", &["gpt-6.1"]),
        ],
    )
    .await;
    assert!(!has_weekly(
        &queue_holds(&pool, m2_manual).await,
        "codex",
        "owner"
    ));
    let active_grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(seed.owner_id)
    .bind(m2_manual)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active_grants, 0);
    let mut tx = pool.begin().await?;
    assert!(matches!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            m2_manual,
            &proof,
            now + TimeDelta::seconds(20),
            Uuid::now_v7(),
        )
        .await,
        Err(CrunchError::InvalidState)
    ));
    tx.rollback().await?;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(m2_manual)
        .fetch_one(&pool)
        .await?;
    assert_eq!(inputs, 0, "source ABA must not add a turn");

    // Совпадающий отчёт не возвращает изменённых очередей и не поднимает поколения.
    let unchanged = vec![
        harness(
            "pi",
            "pi",
            "other",
            &["kimi-coding/k3", codex_model, "openai/y"],
        ),
        harness("codex", "codex", "owner", &["gpt-6.1"]),
    ];
    let released = report(&pool, seed.owner_id, machine_1, unchanged).await;
    assert!(
        released.is_empty(),
        "unchanged report changed queues: {released:?}"
    );
    Ok(())
}

/// Смена модели внутри той же пары не оставляет подходящее удержание квоты без
/// таймера: старое задание становится устаревшим, новое доводит до сброса без
/// переноса старого resume-намерения; это верно и для уже захваченного задания.
async fn same_pair_model_change_rebinds_quota_hold_and_keeps_resume_isolated(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_b = "openai-codex/gpt-6.2-sol";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness("pi", "pi", "owner", &[model_a, model_b])],
    )
    .await;
    sqlx::query(
        "update machine_harnesses
            set settings_midsession=true, settings_midsession_effort=true, models=$2
          where machine_id=$1 and harness='pi'",
    )
    .bind(seed.machine_id)
    .bind(serde_json::json!([
        {"id": model_a, "title": "A", "efforts": ["low", "high"]},
        {"id": model_b, "title": "B", "efforts": ["low", "high"]}
    ]))
    .execute(&pool)
    .await?;
    let now = start();
    let reset = now + TimeDelta::hours(1);

    async fn prepare_hold(
        pool: &PgPool,
        owner: Uuid,
        machine: Uuid,
        model_a: &str,
        reset: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(Seed, Uuid, Value), Box<dyn std::error::Error + Send + Sync>> {
        let seed = Seed {
            owner_id: owner,
            machine_id: machine,
            conversation_id: testkit::seed_conversation(pool, owner, machine).await,
        };
        sqlx::query(
            "update conversations
                set harness='pi', model=$2, effort='low', crunch_enabled=true
              where id=$1",
        )
        .bind(seed.conversation_id)
        .bind(model_a)
        .execute(pool)
        .await?;
        let execution =
            executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
        for state in [
            canterlot_hub::model::ExecutionState::Starting,
            canterlot_hub::model::ExecutionState::Running,
        ] {
            executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
                .await?;
        }
        let _input = submit(pool, &seed).await;
        let (command, _) = dispatch(pool, seed.conversation_id).await;
        outbox::claim_for_send(pool, &command_row(pool, command).await)
            .await?
            .expect("first claim");
        let fact = LimitReached {
            execution_id: execution.execution_id.to_string(),
            provider: "pi".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: reset.timestamp_millis() as u64,
            input_command_id: command.to_string(),
            account: "owner".into(),
            model: String::new(),
        };
        let mut tx = pool.begin().await?;
        limits::on_limit_reached_in_tx(
            &mut tx,
            owner,
            &ExecutionRef {
                execution_id: execution.execution_id,
                conversation_id: seed.conversation_id,
                machine_id: machine,
            },
            &fact,
            &LimitsConfig::default(),
            now,
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        let wake: (Uuid, Value) = sqlx::query_as(
            "select id, payload from scheduled_jobs
              where conversation_id=$1 and kind='wake' and state='pending'
                and payload->>'hold_key'='quota:codex:five_hour'",
        )
        .bind(seed.conversation_id)
        .fetch_one(pool)
        .await?;
        Ok((seed, wake.0, wake.1))
    }

    let (conv, old_job, old_payload) =
        prepare_hold(&pool, seed.owner_id, seed.machine_id, model_a, reset, now).await?;
    assert!(has_quota(
        &queue_holds(&pool, conv.conversation_id).await,
        "codex",
        "owner",
        "five_hour"
    ));
    conversations::change_settings(
        &pool,
        seed.owner_id,
        conv.conversation_id,
        "same-pair-model",
        SettingsPatch {
            model: Some(model_b.into()),
            effort: None,
            permission_mode: None,
            instruction_profile: None,
        },
        Uuid::now_v7(),
    )
    .await?;
    let resume_pending: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(conv.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(!resume_pending, "old resume intent is not transferred");
    let holds = queue_holds(&pool, conv.conversation_id).await;
    assert!(has_quota(&holds, "codex", "owner", "five_hour"));
    let old_state: (String, Option<Value>) =
        sqlx::query_as("select state, result from scheduled_jobs where id=$1")
            .bind(old_job)
            .fetch_one(&pool)
            .await?;
    assert_eq!(old_state.0, "cancelled");
    assert_eq!(old_state.1.as_ref().unwrap()["reason"], "stale_epoch");
    let (new_job, new_payload): (Uuid, Value) = sqlx::query_as(
        "select id, payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex:five_hour'",
    )
    .bind(conv.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_ne!(new_job, old_job);
    assert_eq!(new_payload.get("one_shot"), None);
    // Старое задание не трогает новое состояние даже при прямом вызове.
    let mut tx = pool.begin().await?;
    let stale = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: old_job,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(conv.conversation_id),
            run_at: reset + TimeDelta::seconds(20),
            payload: old_payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        reset + TimeDelta::seconds(60),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(stale, crunch::JobOutcome::Cancelled("stale_epoch"));
    assert!(has_quota(
        &queue_holds(&pool, conv.conversation_id).await,
        "codex",
        "owner",
        "five_hour"
    ));
    // Детерминированный обработчик сброса снимает удержание без лишнего хода.
    let mut tx = pool.begin().await?;
    crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: new_job,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(conv.conversation_id),
            run_at: reset + TimeDelta::seconds(20),
            payload: new_payload.clone(),
            attempts: 0,
        },
        &LimitsConfig::default(),
        reset + TimeDelta::seconds(2000),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(!has_quota(
        &queue_holds(&pool, conv.conversation_id).await,
        "codex",
        "owner",
        "five_hour"
    ));
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(conv.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_inputs, 0);

    // Тот же переход, когда старое задание уже захвачено планировщиком.
    let (locked_conv, locked_old, locked_payload) =
        prepare_hold(&pool, seed.owner_id, seed.machine_id, model_a, reset, now).await?;
    let mut blocker = pool.begin().await?;
    let _: Uuid = sqlx::query_scalar("select id from scheduled_jobs where id=$1 for update")
        .bind(locked_old)
        .fetch_one(&mut *blocker)
        .await?;
    conversations::change_settings(
        &pool,
        seed.owner_id,
        locked_conv.conversation_id,
        "same-pair-locked",
        SettingsPatch {
            model: Some(model_b.into()),
            effort: None,
            permission_mode: None,
            instruction_profile: None,
        },
        Uuid::now_v7(),
    )
    .await?;
    let locked_new: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex:five_hour' and id <> $2",
    )
    .bind(locked_conv.conversation_id)
    .bind(locked_old)
    .fetch_one(&pool)
    .await?;
    blocker.rollback().await?;
    let mut tx = pool.begin().await?;
    let stale = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: locked_old,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(locked_conv.conversation_id),
            run_at: reset + TimeDelta::seconds(20),
            payload: locked_payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        reset + TimeDelta::seconds(60),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(stale, crunch::JobOutcome::Cancelled("stale_epoch"));
    assert!(has_quota(
        &queue_holds(&pool, locked_conv.conversation_id).await,
        "codex",
        "owner",
        "five_hour"
    ));
    let new_payload: Value = sqlx::query_scalar("select payload from scheduled_jobs where id=$1")
        .bind(locked_new)
        .fetch_one(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: locked_new,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(locked_conv.conversation_id),
            run_at: reset + TimeDelta::seconds(20),
            payload: new_payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        reset + TimeDelta::seconds(2000),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(!has_quota(
        &queue_holds(&pool, locked_conv.conversation_id).await,
        "codex",
        "owner",
        "five_hour"
    ));
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(locked_conv.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_inputs, 0);
    Ok(())
}

/// Старое проверенное недельное задание без эпохи после A→outside→A не тратит
/// новое намерение продолжить, но совместимый старый путь без ABA сохранён.
async fn old_verified_timer_does_not_spend_new_resume_after_aba(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "synthetic-small";
    let model_b = "synthetic-large";
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness("synthetic", "claude", "owner", &[model_a, model_b])],
    )
    .await;
    sqlx::query(
        "update machine_harnesses
            set settings_midsession=true, settings_midsession_effort=true, models=$2
          where machine_id=$1 and harness='synthetic'",
    )
    .bind(seed.machine_id)
    .bind(serde_json::json!([
        {"id": model_a, "title": "Small", "efforts": ["low", "high"]},
        {"id": model_b, "title": "Large", "efforts": ["low", "high"]}
    ]))
    .execute(&pool)
    .await?;
    sqlx::query(
        "update conversations
            set harness='synthetic', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(model_a)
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
    let reset = now + TimeDelta::hours(1);
    let old_job = Uuid::now_v7();
    let old_payload = serde_json::json!({
        "provider": "claude",
        "window": "weekly",
        "hold_key": "weekly:claude",
        "verified": true
    });
    sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'wake',$2,$3,$4,$5)",
    )
    .bind(old_job)
    .bind(seed.owner_id)
    .bind(seed.conversation_id)
    .bind(now)
    .bind(&old_payload)
    .execute(&pool)
    .await?;
    let mut blocker = pool.begin().await?;
    let _: Uuid = sqlx::query_scalar("select id from scheduled_jobs where id=$1 for update")
        .bind(old_job)
        .fetch_one(&mut *blocker)
        .await?;
    for (key, model) in [("aba-out", model_b), ("aba-back", model_a)] {
        conversations::change_settings(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            key,
            SettingsPatch {
                model: Some(model.into()),
                effort: None,
                permission_mode: None,
                instruction_profile: None,
            },
            Uuid::now_v7(),
        )
        .await?;
    }
    blocker.rollback().await?;
    // Новое намерение продолжить после ABA: пауза claude сбрасывается в удержание.
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(seed.conversation_id)
        .bind(serde_json::json!([{
            "reason": "limit_reached",
            "provider": "claude",
            "window": "five_hour",
            "resets_at": reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }]))
        .execute(&pool)
        .await?;
    assert_eq!(
        crunch::resume_at_reset(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            "new-intent",
            &LimitsConfig::default(),
            now + TimeDelta::seconds(5),
            Uuid::now_v7(),
        )
        .await?,
        crunch::ResumeAtResetOutcome::Armed
    );
    let new_job: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending' and id <> $2
            and payload->>'hold_key'='quota:claude:five_hour'",
    )
    .bind(seed.conversation_id)
    .bind(old_job)
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: old_job,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(seed.conversation_id),
            run_at: now,
            payload: old_payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        reset + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(outcome, crunch::JobOutcome::Cancelled("stale_epoch"));
    assert!(has_quota(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner",
        "five_hour"
    ));
    let resume_pending: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(resume_pending, "new resume intent survives old timer");
    let new_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(new_job)
        .fetch_one(&pool)
        .await?;
    assert_eq!(new_state, "pending");
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_inputs, 0);
    Ok(())
}

/// Старый однопровайдерный разговор без модели получает единый путь типизированного
/// разрешения от ручного действия до захвата, а голая метка не освобождает.
async fn legacy_no_model_typed_reserve_consistent_through_claim(pool: PgPool) -> TestResult {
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
            set harness='synthetic', model='', effort='low', crunch_enabled=true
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
    let now = start();
    let reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));
    // Голый срок без grant не освобождает даже в старом разговоре без модели.
    sqlx::query("update conversations set reserve_override_until=$2 where id=$1")
        .bind(seed.conversation_id)
        .bind(reset)
        .execute(&pool)
        .await?;
    let _input = submit(&pool, &seed).await;
    let outcome = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|reason| matches!(reason, BlockReason::Held(holds) if has_weekly(holds, "claude", "owner")))),
        "bare timestamp must not release legacy no-model reserve: {outcome:?}"
    );
    let mut conn = pool.acquire().await?;
    let proof = crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, seed.conversation_id)
        .await?
        .expect("legacy reserve proof");
    drop(conn);
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(10),
            Uuid::now_v7(),
        )
        .await?,
        SpendOutcome::Continued
    );
    tx.commit().await?;
    assert!(!has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));
    // Обычное правило того же окна уважает типизированный grant и не возвращает hold.
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now + TimeDelta::seconds(11),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(!has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));
    let (command, _) = dispatch(&pool, seed.conversation_id).await;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command).await)
        .await?
        .expect("typed legacy grant allows first claim");
    assert!(claimed.newly_claimed);
    // Реальная смена порога отзывает типизированное разрешение и возвращает hold.
    let mut tx = pool.begin().await?;
    limit_settings::save_in_tx(
        &mut tx,
        seed.owner_id,
        &LimitsConfig::default(),
        Some(LimitSettings {
            warn_remaining_pct: 20,
            danger_remaining_pct: 5,
            reserve_remaining_pct: 4,
        }),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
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
    let mut tx = pool.begin().await?;
    assert!(matches!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(20),
            Uuid::now_v7(),
        )
        .await,
        Err(CrunchError::InvalidState)
    ));
    tx.rollback().await?;
    Ok(())
}

/// Небольшая поправка наблюдения не расходится с активным эпизодом резерва, а
/// старая активная запись без эпизода получает явную узкую инициализацию.
async fn reserve_reset_correction_and_upgrade_bootstrap(pool: PgPool) -> TestResult {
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
    let now = start();
    let reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let mut conn = pool.acquire().await?;
    let proof = crunch::reserve_hold_proof_in_tx(&mut conn, seed.owner_id, seed.conversation_id)
        .await?
        .expect("reserve proof before reset correction");
    drop(conn);
    // Небольшая поправка наблюдения (+5 минут, ниже допуска смены окна).
    sqlx::query(
        "update provider_limits set weekly_resets_at=$1, weekly_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(reset + TimeDelta::minutes(5))
    .bind(now + TimeDelta::seconds(5))
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(10),
            Uuid::now_v7(),
        )
        .await?,
        SpendOutcome::Continued
    );
    tx.commit().await?;
    let active_episode: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='claude' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        active_episode, proof.episode_id,
        "shared episode did not rotate"
    );

    // Обновлённая старая запись без quota_episodes: GET не пишет, явная
    // инициализация создаёт эпизод без разрешения, затем proof выдаёт grant.
    let legacy = testkit::seed(&pool).await;
    report(
        &pool,
        legacy.owner_id,
        legacy.machine_id,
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
    .bind(legacy.conversation_id)
    .execute(&pool)
    .await?;
    let legacy_reset = now + TimeDelta::days(3);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(legacy_reset)
    .bind(now)
    .execute(&pool)
    .await?;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(legacy.conversation_id)
        .bind(serde_json::json!([{
            "reason": "weekly_reserve",
            "provider": "claude",
            "account": "owner",
            "resets_at": legacy_reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        }]))
        .execute(&pool)
        .await?;
    sqlx::query("update conversations set reserve_override_until=$2 where id=$1")
        .bind(legacy.conversation_id)
        .bind(legacy_reset)
        .execute(&pool)
        .await?;
    let episodes_before: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and kind='weekly_reserve' and state='active'",
    )
    .bind(legacy.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes_before, 0);
    let mut conn = pool.acquire().await?;
    assert!(
        crunch::reserve_hold_proof_in_tx(&mut conn, legacy.owner_id, legacy.conversation_id)
            .await?
            .is_none(),
        "GET without episode returns None"
    );
    drop(conn);
    let episodes_after_get: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and kind='weekly_reserve' and state='active'",
    )
    .bind(legacy.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes_after_get, 0, "normal read must not write");
    let mut tx = pool.begin().await?;
    let initialized = crunch::initialize_reserve_episode_in_tx(
        &mut tx,
        legacy.owner_id,
        legacy.conversation_id,
        now + TimeDelta::seconds(15),
    )
    .await?
    .expect("initialized reserve proof");
    tx.commit().await?;
    let grants_after_init: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(legacy.owner_id)
    .bind(legacy.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        grants_after_init, 0,
        "initialization does not create a grant"
    );
    let mut tx = pool.begin().await?;
    assert_eq!(
        crunch::spend_reserve_for_hold_in_tx(
            &mut tx,
            legacy.owner_id,
            legacy.conversation_id,
            &initialized,
            now + TimeDelta::seconds(20),
            Uuid::now_v7(),
        )
        .await?,
        SpendOutcome::Continued
    );
    tx.commit().await?;
    let active_grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(legacy.owner_id)
    .bind(legacy.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active_grants, 1);
    Ok(())
}

/// Разрешение другой модели того же префикса не допускает замороженную выдачу
/// старой модели: захват сверяет payload с текущей доставкой и возвращает ввод на
/// новую попытку без потери действующего разрешения и без удержания.
async fn reserve_grant_for_other_model_does_not_authorize_frozen_claim(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_b = "openai-codex/gpt-6.2-sol";
    prepare_pi_machine(&pool, seed.owner_id, seed.machine_id, &[model_a, model_b]).await;
    set_pi_model(&pool, seed.conversation_id, model_a).await;
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(3);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "codex",
        "owner"
    ));

    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "select-a",
        SettingsPatch {
            model: Some(model_a.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    let proof_a = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(proof_a.effective_model, model_a);
    assert!(proof_a.pending);
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof_a,
            now + TimeDelta::seconds(5),
        )
        .await,
        SpendOutcome::Continued
    );
    let input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(payload["settings"]["model"], model_a);

    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "select-b",
        SettingsPatch {
            model: Some(model_b.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    let proof_b = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(proof_b.effective_model, model_b);
    assert!(proof_b.pending);
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof_b,
            now + TimeDelta::seconds(6),
        )
        .await,
        SpendOutcome::Continued
    );
    let grant_b = active_grant_id(&pool, seed.owner_id, seed.conversation_id)
        .await
        .expect("spent proof created grant B");

    assert!(
        outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
            .await?
            .is_none(),
        "grant for B must not admit frozen A"
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 0, "refused claim must not stamp frozen A");
    let (delivery_state, claimed_at, result): (String, Option<DateTime<Utc>>, Value) =
        sqlx::query_as(
            "select delivery_state, dispatch_claimed_at, result from commands where id=$1",
        )
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(delivery_state, "held");
    assert!(claimed_at.is_none());
    assert_eq!(result["reason"], "delivery_changed");
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "queued");
    let slot: String =
        sqlx::query_scalar("select run_slot from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(slot, "free");
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(
        !has_weekly(&holds, "codex", "owner"),
        "refusal must not leave a stale weekly hold: {holds:?}"
    );
    assert_eq!(
        active_grant_id(&pool, seed.owner_id, seed.conversation_id).await,
        Some(grant_b),
        "refusal must keep B's grant"
    );
    let attempt_after_refusal: i32 =
        sqlx::query_scalar("select dispatch_attempt from commands where id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(attempt_after_refusal, 1);

    let outcome = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: retry_command,
        attempt: retry_attempt,
        ..
    } = outcome
    else {
        panic!("expected revalidated dispatch, got {outcome:?}");
    };
    assert_eq!(retry_command, command_id);
    assert_eq!(retry_attempt, 2);
    let same_input: Uuid = sqlx::query_scalar("select id from inputs where command_id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(same_input, input.input_id);
    let retry_payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(retry_payload["settings"]["model"], model_b);
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("revalidated input B is admitted by grant B");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, String, String, i32) = sqlx::query_as(
        "select target_kind, subscription, account, sent_model, dispatch_attempt
           from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        assignment,
        (
            "pair".into(),
            "codex".into(),
            "owner".into(),
            model_b.into(),
            2
        )
    );
    let attempts: Vec<i32> = sqlx::query_scalar(
        "select dispatch_attempt from quota_dispatch_assignments
          where command_id=$1 order by dispatch_attempt",
    )
    .bind(command_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(attempts, vec![2], "no stamp for frozen A");
    assert_eq!(
        active_grant_id(&pool, seed.owner_id, seed.conversation_id).await,
        Some(grant_b)
    );
    let next = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        !matches!(next, DispatchOutcome::Dispatched { .. }),
        "claimed input must not loop into another dispatch: {next:?}"
    );
    let commands: (i64, Option<i32>) = sqlx::query_as(
        "select count(*), max(dispatch_attempt) from commands
          where conversation_id=$1 and kind='deliver_input'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(commands, (1, Some(2)), "no busy loop or extra command");
    Ok(())
}

/// Возврат A→B→A с новым разрешением A допускает замороженную A только по
/// обновлённому разрешению A; старое разрешение B отозвано и не воскресает.
async fn frozen_claim_after_aba_requires_renewed_grant(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_b = "openai-codex/gpt-6.2-sol";
    prepare_pi_machine(&pool, seed.owner_id, seed.machine_id, &[model_a, model_b]).await;
    set_pi_model(&pool, seed.conversation_id, model_a).await;
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(3);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "aba-select-a",
        SettingsPatch {
            model: Some(model_a.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    let proof_a = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof_a,
            now + TimeDelta::seconds(5),
        )
        .await,
        SpendOutcome::Continued
    );
    let grant_a1 = active_grant_id(&pool, seed.owner_id, seed.conversation_id)
        .await
        .expect("first grant A");
    let _input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(payload["settings"]["model"], model_a);

    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "aba-select-b",
        SettingsPatch {
            model: Some(model_b.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    let proof_b = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof_b,
            now + TimeDelta::seconds(6),
        )
        .await,
        SpendOutcome::Continued
    );
    let grant_b = active_grant_id(&pool, seed.owner_id, seed.conversation_id)
        .await
        .expect("grant B");
    assert_ne!(grant_a1, grant_b);

    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "aba-select-a-again",
        SettingsPatch {
            model: Some(model_a.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        active_grant_id(&pool, seed.owner_id, seed.conversation_id).await,
        None,
        "switch back to A revokes B and does not revive old A"
    );
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "codex",
        "owner"
    ));
    let renewed = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(renewed.effective_model, model_a);
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &renewed,
            now + TimeDelta::seconds(7),
        )
        .await,
        SpendOutcome::Continued
    );
    let grant_a2 = active_grant_id(&pool, seed.owner_id, seed.conversation_id)
        .await
        .expect("renewed grant A");
    assert_ne!(grant_a2, grant_a1);
    assert_ne!(grant_a2, grant_b);
    let b_revoked: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from quota_reserve_grants where id=$1")
            .bind(grant_b)
            .fetch_one(&pool)
            .await?;
    assert!(b_revoked.is_some(), "grant B is revoked after leaving B");

    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("renewed A grant admits current effective A");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, i32) = sqlx::query_as(
        "select sent_model, subscription, dispatch_attempt
           from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment, (model_a.into(), "codex".into(), 1));
    assert_eq!(
        active_grant_id(&pool, seed.owner_id, seed.conversation_id).await,
        Some(grant_a2)
    );
    Ok(())
}

/// Наблюдённый новый недельный сброс до задания правила сразу блокирует старую
/// выдачу без ротации эпизода на чтении; правило затем само переносит окно.
async fn observed_weekly_rollover_blocks_grant_at_claim_without_rule(pool: PgPool) -> TestResult {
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
    let legacy = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='synthetic', model='', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(legacy)
    .execute(&pool)
    .await?;
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    start_live(&pool, seed.owner_id, legacy).await;
    let legacy_seed = Seed {
        owner_id: seed.owner_id,
        machine_id: seed.machine_id,
        conversation_id: legacy,
    };
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "claude", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "claude", "owner", now).await;
    for conversation in [seed.conversation_id, legacy] {
        assert!(has_weekly(
            &queue_holds(&pool, conversation).await,
            "claude",
            "owner"
        ));
    }
    let proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    let legacy_proof = reserve_proof_for(&pool, seed.owner_id, legacy).await;
    assert_eq!(legacy_proof.effective_model, "");
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(1),
        )
        .await,
        SpendOutcome::Continued
    );
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            legacy,
            &legacy_proof,
            now + TimeDelta::seconds(2),
        )
        .await,
        SpendOutcome::Continued
    );
    let _normal_input = submit(&pool, &seed).await;
    let _legacy_input = submit(&pool, &legacy_seed).await;
    let (normal_command, normal_attempt) = dispatch(&pool, seed.conversation_id).await;
    let (legacy_command, legacy_attempt) = dispatch(&pool, legacy).await;
    assert_eq!((normal_attempt, legacy_attempt), (1, 1));

    let new_reset = reset + TimeDelta::days(7);
    let at = now + TimeDelta::seconds(5);
    observe_weekly(
        &pool,
        seed.owner_id,
        seed.machine_id,
        "claude",
        "owner",
        960,
        new_reset,
        at,
    )
    .await;
    let row: (Option<DateTime<Utc>>, Option<DateTime<Utc>>, bool) = sqlx::query_as(
        "select weekly_reserve_resets_at, weekly_resets_at, weekly_reserve_active
           from provider_limits where provider='claude' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(row, (Some(reset), Some(new_reset), true));
    let pending_rule: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='limit_rule' and state='pending'
            and payload->>'provider'='claude' and coalesce(payload->>'account','owner')='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(pending_rule > 0);

    let mut conn = pool.acquire().await?;
    let delivery =
        canterlot_hub::limits_exemption::next_resolved_in_tx(&mut conn, seed.conversation_id)
            .await?
            .expect("normal delivery");
    let binding = delivery.binding().cloned().expect("binding");
    let pair = delivery.pair().cloned().expect("pair");
    assert!(matches!(
        validate_reserve_grant_in_tx(
            &mut conn,
            seed.owner_id,
            seed.conversation_id,
            &pair,
            &binding,
            now + TimeDelta::seconds(10),
        )
        .await?,
        GrantValidation::Stale {
            reason: "episode",
            ..
        }
    ));
    drop(conn);

    for (conversation, command) in [
        (seed.conversation_id, normal_command),
        (legacy, legacy_command),
    ] {
        assert!(
            outbox::claim_for_send(&pool, &command_row(&pool, command).await)
                .await?
                .is_none(),
            "observed rollover must block claim before limit_rule for {conversation}"
        );
        let assignments: i64 = sqlx::query_scalar(
            "select count(*) from quota_dispatch_assignments where command_id=$1",
        )
        .bind(command)
        .fetch_one(&pool)
        .await?;
        assert_eq!(assignments, 0);
        let state: (String, Value) =
            sqlx::query_as("select delivery_state, result from commands where id=$1")
                .bind(command)
                .fetch_one(&pool)
                .await?;
        assert_eq!(state.0, "held");
        assert_eq!(state.1["reason"], "quota_hold");
        let holds = queue_holds(&pool, conversation).await;
        assert_eq!(
            weekly_reset(&holds, "claude", "owner"),
            Some(Some(new_reset)),
            "hold must carry the authoritative window reset"
        );
    }
    let active_episode: (Uuid, Option<DateTime<Utc>>) = sqlx::query_as(
        "select id, resets_at from quota_episodes
          where owner_id=$1 and subscription='claude' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'
          order by opened_at desc, id desc limit 1",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        active_episode,
        (proof.episode_id, Some(reset)),
        "claim read must not rotate the shared episode"
    );
    let weekly_reason = quota_store::weekly_reason_key("claude", "owner");
    let epochs_before: Vec<i64> = sqlx::query_scalar(
        "select coalesce((select generation from quota_hold_epochs
                           where conversation_id=$1 and reason_key=$2), 0)",
    )
    .bind(seed.conversation_id)
    .bind(&weekly_reason)
    .fetch_all(&pool)
    .await?;
    let legacy_epoch_before: i64 = sqlx::query_scalar(
        "select coalesce((select generation from quota_hold_epochs
                           where conversation_id=$1 and reason_key=$2), 0)",
    )
    .bind(legacy)
    .bind(&weekly_reason)
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::reconcile_after_report_in_tx(
        &mut tx,
        seed.owner_id,
        &[],
        now + TimeDelta::seconds(15),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    for conversation in [seed.conversation_id, legacy] {
        let holds = queue_holds(&pool, conversation).await;
        assert_eq!(
            weekly_reset(&holds, "claude", "owner"),
            Some(Some(new_reset)),
            "reconciliation keeps the authoritative reset before limit_rule"
        );
    }
    let epochs_after: Vec<i64> = sqlx::query_scalar(
        "select coalesce((select generation from quota_hold_epochs
                           where conversation_id=$1 and reason_key=$2), 0)",
    )
    .bind(seed.conversation_id)
    .bind(&weekly_reason)
    .fetch_all(&pool)
    .await?;
    assert_eq!(epochs_after, epochs_before, "hold epoch must not churn");
    let legacy_epoch_after: i64 = sqlx::query_scalar(
        "select coalesce((select generation from quota_hold_epochs
                           where conversation_id=$1 and reason_key=$2), 0)",
    )
    .bind(legacy)
    .bind(&weekly_reason)
    .fetch_one(&pool)
    .await?;
    assert_eq!(legacy_epoch_after, legacy_epoch_before);
    let reconciled_episode: (Uuid, Option<DateTime<Utc>>) = sqlx::query_as(
        "select id, resets_at from quota_episodes
          where owner_id=$1 and subscription='claude' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'
          order by opened_at desc, id desc limit 1",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(reconciled_episode, active_episode);

    run_weekly_rule(
        &pool,
        seed.owner_id,
        "claude",
        "owner",
        now + TimeDelta::seconds(20),
    )
    .await;
    let moved_episode: (Uuid, Option<DateTime<Utc>>) = sqlx::query_as(
        "select id, resets_at from quota_episodes
          where owner_id=$1 and subscription='claude' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'
          order by opened_at desc, id desc limit 1",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_ne!(moved_episode.0, proof.episode_id);
    assert_eq!(moved_episode.1, Some(new_reset));
    for conversation in [seed.conversation_id, legacy] {
        let holds = queue_holds(&pool, conversation).await;
        assert_eq!(
            weekly_reset(&holds, "claude", "owner"),
            Some(Some(new_reset)),
            "rule keeps the current window hold"
        );
    }
    Ok(())
}

/// Небольшая поправка срока наблюдения (+5 минут) остаётся тем же окном и не
/// мешает захвату по действующему разрешению.
async fn observed_weekly_small_correction_keeps_grant_at_claim(pool: PgPool) -> TestResult {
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
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "claude", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "claude", "owner", now).await;
    let proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(1),
        )
        .await,
        SpendOutcome::Continued
    );
    let _input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);
    let corrected = reset + TimeDelta::minutes(5);
    let at = now + TimeDelta::minutes(5);
    observe_weekly(
        &pool,
        seed.owner_id,
        seed.machine_id,
        "claude",
        "owner",
        960,
        corrected,
        at,
    )
    .await;
    let row: (Option<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select weekly_reserve_resets_at, weekly_resets_at from provider_limits
          where provider='claude' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(row, (Some(reset), Some(corrected)));
    let mut tx = pool.begin().await?;
    crunch::reconcile_after_report_in_tx(
        &mut tx,
        seed.owner_id,
        &[],
        now + TimeDelta::minutes(7),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let row: (Option<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select weekly_reserve_resets_at, weekly_resets_at from provider_limits
          where provider='claude' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(row, (Some(reset), Some(corrected)));
    let episode_before_claim: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='claude' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episode_before_claim, proof.episode_id);
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("+5m correction keeps the active grant");
    assert!(claimed.newly_claimed);
    let assignment: (String, i32) = sqlx::query_as(
        "select sent_model, dispatch_attempt from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment, ("synthetic-small".into(), 1));
    let active_episode: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='claude' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active_episode, proof.episode_id);
    Ok(())
}

/// Правило входа не ставит удержание и не отзывает выдачу разговору, который
/// переключился в модель вне подписки, пока правило ждало очередь.
async fn weekly_rule_entry_races_model_switch_to_outside(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_out = "openai/gpt-6.1";
    prepare_pi_machine(&pool, seed.owner_id, seed.machine_id, &[model_a, model_out]).await;
    set_pi_model(&pool, seed.conversation_id, model_a).await;
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    let input = submit(&pool, &seed).await;
    let (command, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;

    let mut barrier = pool.begin().await?;
    sqlx::query("select id from conversations where id=$1 for update")
        .bind(seed.conversation_id)
        .fetch_one(&mut *barrier)
        .await?;
    let barrier_pid = pid(&mut barrier).await;
    let owner = seed.owner_id;
    let moving = seed.conversation_id;
    let pool_cs = pool.clone();
    let change_task = tokio::spawn(async move {
        conversations::change_settings(
            &pool_cs,
            owner,
            moving,
            "entry-race",
            SettingsPatch {
                model: Some(model_out.into()),
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    let pool_rule = pool.clone();
    let at = now + TimeDelta::seconds(1);
    let rule_task = tokio::spawn(async move {
        let mut tx = pool_rule.begin().await?;
        let effect = crunch::apply_weekly_rule_in_tx(
            &mut tx,
            owner,
            "codex",
            "owner",
            &LimitsConfig::default(),
            at,
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok::<crunch::WeeklyEffect, sqlx::Error>(effect)
    });
    waiting_behind(&pool, barrier_pid, 2).await;
    barrier.rollback().await?;
    let _ = change_task.await??;
    let effect = rule_task.await??;

    assert!(
        !effect.entered.contains(&moving),
        "rule must not enter reserve for now-independent chat: {effect:?}"
    );
    assert!(
        !effect.withdrawn.contains(&moving),
        "rule must not withdraw dispatch of now-independent chat: {effect:?}"
    );
    let holds = queue_holds(&pool, moving).await;
    assert!(
        !has_weekly(&holds, "codex", "owner"),
        "no stale hold after concurrent switch: {holds:?}"
    );
    let pending_model: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pending_model.as_deref(), Some(model_out));
    let withdrawals: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='withdraw_input'",
    )
    .bind(moving)
    .fetch_one(&pool)
    .await?;
    assert_eq!(withdrawals, 0, "no stale withdrawal command");
    let state: (String, Option<DateTime<Utc>>) =
        sqlx::query_as("select delivery_state, dispatch_claimed_at from commands where id=$1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, (String::from("pending"), None));
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "dispatched");
    Ok(())
}

/// Выход из резерва не оставляет ложного удержания разговору, который перешёл
/// в подписку вне списка очередей выхода; ожидание очереди брата не держит его
/// очередь и не берёт advisory под очередью.
async fn weekly_rule_exit_races_model_switch_from_outside(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_out = "openai/gpt-6.1";
    prepare_pi_machine(&pool, seed.owner_id, seed.machine_id, &[model_a, model_out]).await;
    let moving = seed.conversation_id;
    set_pi_model(&pool, moving, model_out).await;
    let sibling = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    set_pi_model(&pool, sibling, model_a).await;
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    assert!(
        !has_weekly(&queue_holds(&pool, moving).await, "codex", "owner"),
        "outside model starts without reserve hold"
    );
    assert!(has_weekly(
        &queue_holds(&pool, sibling).await,
        "codex",
        "owner"
    ));
    sqlx::query(
        "update provider_limits set weekly_low_count=2
          where provider='codex' and account='owner'",
    )
    .execute(&pool)
    .await?;

    let mut barrier = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(sibling)
        .fetch_one(&mut *barrier)
        .await?;
    let barrier_pid = pid(&mut barrier).await;
    let owner = seed.owner_id;
    let (leave_pid_tx, leave_pid_rx) = tokio::sync::oneshot::channel();
    let pool_leave = pool.clone();
    let at = now + TimeDelta::seconds(2);
    let leave_task = tokio::spawn(async move {
        let mut tx = pool_leave.begin().await?;
        let backend: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await?;
        let _ = leave_pid_tx.send(backend);
        let effect = crunch::apply_weekly_rule_in_tx(
            &mut tx,
            owner,
            "codex",
            "owner",
            &LimitsConfig::default(),
            at,
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok::<crunch::WeeklyEffect, sqlx::Error>(effect)
    });
    let leave_pid = leave_pid_rx.await.expect("leave backend pid");
    waiting_behind(&pool, barrier_pid, 1).await;

    let pool_cs = pool.clone();
    let change_task = tokio::spawn(async move {
        conversations::change_settings(
            &pool_cs,
            owner,
            moving,
            "exit-race",
            SettingsPatch {
                model: Some(model_a.into()),
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(&pool, leave_pid, 1).await;
    // Пока смена модели ждёт строку пары, очередь этого разговора свободна.
    let mut probe = pool.begin().await?;
    assert_free(
        &mut probe,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        moving,
    )
    .await;
    probe.rollback().await?;
    barrier.rollback().await?;
    let _ = change_task.await??;
    let _effect = leave_task.await??;

    let active: bool = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits
          where provider='codex' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(!active, "rule left the reserve");
    let pending_model: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pending_model.as_deref(), Some(model_a));
    let moving_holds = queue_holds(&pool, moving).await;
    assert!(
        !has_weekly(&moving_holds, "codex", "owner"),
        "leave must not leave a stale hold on switched chat: {moving_holds:?}"
    );
    let sibling_holds = queue_holds(&pool, sibling).await;
    assert!(
        !has_weekly(&sibling_holds, "codex", "owner"),
        "leave clears the sibling hold: {sibling_holds:?}"
    );
    Ok(())
}

/// Отказ от ожидающей смены модели под очередью не ставит удержание по старому
/// активному состоянию пары, если выход из резерва ещё не зафиксирован: первый
/// вызов получает временный отказ, повтор после выхода применяет квитанцию без
/// ложного удержания, отзыва выдачи или потери события отказа настроек.
async fn settings_rejection_fallback_retries_without_stale_reserve(pool: PgPool) -> TestResult {
    use canterlot_hub::{
        delivery::receipts::{self, ApplyOutcome, InputReceipt},
        model::InputState,
    };

    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_out = "openai/gpt-6.1";
    prepare_pi_machine(&pool, seed.owner_id, seed.machine_id, &[model_a, model_out]).await;
    let moving = seed.conversation_id;
    set_pi_model(&pool, moving, model_a).await;
    start_live(&pool, seed.owner_id, moving).await;
    let sibling = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    set_pi_model(&pool, sibling, model_a).await;
    let now = persisted_time(&pool, moving).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    assert!(has_weekly(
        &queue_holds(&pool, moving).await,
        "codex",
        "owner"
    ));
    assert!(has_weekly(
        &queue_holds(&pool, sibling).await,
        "codex",
        "owner"
    ));
    conversations::change_settings(
        &pool,
        seed.owner_id,
        moving,
        "receipt-fallback-select-out",
        SettingsPatch {
            model: Some(model_out.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        !has_weekly(&queue_holds(&pool, moving).await, "codex", "owner"),
        "pending outside model releases moving chat"
    );
    let input = submit(&pool, &seed).await;
    let (command, attempt) = dispatch(&pool, moving).await;
    assert_eq!(attempt, 1);
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command)
        .fetch_one(&pool)
        .await?;
    assert_eq!(payload["settings"]["model"], model_out);
    sqlx::query(
        "update provider_limits set weekly_low_count=2
          where provider='codex' and account='owner'",
    )
    .execute(&pool)
    .await?;

    let mut barrier = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(sibling)
        .fetch_one(&mut *barrier)
        .await?;
    let barrier_pid = pid(&mut barrier).await;
    let owner = seed.owner_id;
    let (leave_pid_tx, leave_pid_rx) = tokio::sync::oneshot::channel();
    let pool_leave = pool.clone();
    let at = now + TimeDelta::seconds(1);
    let leave_task = tokio::spawn(async move {
        let mut tx = pool_leave.begin().await?;
        let backend: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await?;
        let _ = leave_pid_tx.send(backend);
        let effect = crunch::apply_weekly_rule_in_tx(
            &mut tx,
            owner,
            "codex",
            "owner",
            &LimitsConfig::default(),
            at,
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok::<crunch::WeeklyEffect, sqlx::Error>(effect)
    });
    let leave_pid = leave_pid_rx.await.expect("leave backend pid");
    waiting_behind(&pool, barrier_pid, 1).await;

    let receipt = InputReceipt::RejectedBeforeTransmission {
        reason: "settings_unavailable".into(),
    };
    let done = AtomicBool::new(false);
    let receipt_future = async {
        let result =
            receipts::apply_input_receipt(&pool, command, 1, receipt.clone(), Uuid::now_v7()).await;
        done.store(true, Ordering::SeqCst);
        result
    };
    let probe = async {
        finishes_without_waiting(&pool, leave_pid, &done).await;
    };
    let (result, ()) = tokio::join!(receipt_future, probe);
    let busy = result.expect_err("uncommitted leave must make the fallback retryable");
    assert!(
        canterlot_hub::dberr::describe(&busy).is_unavailable(),
        "busy marker must be a genuine unavailable retry: {busy:?}"
    );
    let pending_model: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pending_model.as_deref(), Some(model_out));
    let (delivery_state, result, claimed_at): (String, Option<Value>, Option<DateTime<Utc>>) =
        sqlx::query_as(
            "select delivery_state, result, dispatch_claimed_at from commands where id=$1",
        )
        .bind(command)
        .fetch_one(&pool)
        .await?;
    assert_eq!(delivery_state, "pending");
    assert!(result.is_none());
    assert!(claimed_at.is_none());
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "dispatched");
    let withdrawals: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='withdraw_input'",
    )
    .bind(moving)
    .fetch_one(&pool)
    .await?;
    assert_eq!(withdrawals, 0, "busy fallback must not withdraw");
    let rejected_events: i64 = sqlx::query_scalar(
        "select count(*) from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload->'rejected'->>'reason'='settings_unavailable'",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_one(&pool)
    .await?;
    assert_eq!(rejected_events, 0, "rolled back receipt emits no event");
    assert!(
        !has_weekly(&queue_holds(&pool, moving).await, "codex", "owner"),
        "rolled back receipt leaves no stale hold"
    );

    barrier.rollback().await?;
    let _effect = leave_task.await??;
    let active: bool = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits
          where provider='codex' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(!active, "leave committed");
    assert!(
        !has_weekly(&queue_holds(&pool, sibling).await, "codex", "owner"),
        "leave cleared sibling hold"
    );

    let outcome = receipts::apply_input_receipt(&pool, command, 1, receipt, Uuid::now_v7()).await?;
    assert_eq!(
        outcome,
        ApplyOutcome::Applied {
            input_state: InputState::Rejected
        }
    );
    let pending_after: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert!(pending_after.is_none(), "rejected pending model is dropped");
    let (delivery_state, last_status, result): (String, Option<String>, Option<Value>) =
        sqlx::query_as("select delivery_state, last_status, result from commands where id=$1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(delivery_state, "completed");
    assert_eq!(last_status.as_deref(), Some("rejected_before_transmission"));
    assert_eq!(result.as_ref().unwrap()["reason"], "settings_unavailable");
    let input_state: (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(input.input_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        input_state,
        (
            String::from("rejected"),
            Some("settings_unavailable".to_owned())
        )
    );
    let rejected_event: Option<Value> = sqlx::query_scalar(
        "select payload from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload ? 'rejected'
          order by scope_seq desc limit 1",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_optional(&pool)
    .await?;
    let rejected_event = rejected_event.expect("settings rejection event");
    assert_eq!(rejected_event["rejected"]["reason"], "settings_unavailable");
    assert_eq!(
        rejected_event["rejected"]["keys"],
        serde_json::json!(["model"])
    );
    let withdrawals: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='withdraw_input'",
    )
    .bind(moving)
    .fetch_one(&pool)
    .await?;
    assert_eq!(withdrawals, 0, "retry leaves no stale withdrawal");
    assert!(
        !has_weekly(&queue_holds(&pool, moving).await, "codex", "owner"),
        "retry after leave leaves no stale hold"
    );
    Ok(())
}

/// Отбрасывание негодной ожидающей модели при выдаче под очередью так же
/// немедленно упирается в незавершённый выход из резерва, не блокируясь на паре
/// и не теряя повтор: после выхода выдача проходит с подтверждённой моделью.
async fn pending_revalidation_fallback_at_dispatch_retries_without_stale_hold(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_out = "openai/gpt-6.1";
    prepare_pi_machine(&pool, seed.owner_id, seed.machine_id, &[model_a, model_out]).await;
    let moving = seed.conversation_id;
    set_pi_model(&pool, moving, model_a).await;
    start_live(&pool, seed.owner_id, moving).await;
    let sibling = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    set_pi_model(&pool, sibling, model_a).await;
    let now = persisted_time(&pool, moving).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    conversations::change_settings(
        &pool,
        seed.owner_id,
        moving,
        "dispatch-fallback-select-out",
        SettingsPatch {
            model: Some(model_out.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    assert!(!has_weekly(
        &queue_holds(&pool, moving).await,
        "codex",
        "owner"
    ));
    let input = submit(&pool, &seed).await;
    let narrow = HarnessInfo {
        harness: "pi".into(),
        provider: "pi".into(),
        title: "pi".into(),
        account: "owner".into(),
        settings_midsession: true,
        settings_midsession_effort: Some(true),
        models: vec![ModelInfo {
            id: model_a.into(),
            title: model_a.into(),
            efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        }],
        ..Default::default()
    };
    report(&pool, seed.owner_id, seed.machine_id, vec![narrow]).await;
    let pending_model: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pending_model.as_deref(), Some(model_out));
    assert!(!has_weekly(
        &queue_holds(&pool, moving).await,
        "codex",
        "owner"
    ));
    sqlx::query(
        "update provider_limits set weekly_low_count=2
          where provider='codex' and account='owner'",
    )
    .execute(&pool)
    .await?;

    let mut barrier = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(sibling)
        .fetch_one(&mut *barrier)
        .await?;
    let barrier_pid = pid(&mut barrier).await;
    let owner = seed.owner_id;
    let (leave_pid_tx, leave_pid_rx) = tokio::sync::oneshot::channel();
    let pool_leave = pool.clone();
    let at = now + TimeDelta::seconds(2);
    let leave_task = tokio::spawn(async move {
        let mut tx = pool_leave.begin().await?;
        let backend: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await?;
        let _ = leave_pid_tx.send(backend);
        let effect = crunch::apply_weekly_rule_in_tx(
            &mut tx,
            owner,
            "codex",
            "owner",
            &LimitsConfig::default(),
            at,
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok::<crunch::WeeklyEffect, sqlx::Error>(effect)
    });
    let leave_pid = leave_pid_rx.await.expect("leave backend pid");
    waiting_behind(&pool, barrier_pid, 1).await;

    let done = AtomicBool::new(false);
    let dispatch_future = async {
        let result = dispatch_next(&pool, moving, gate(), Uuid::now_v7()).await;
        done.store(true, Ordering::SeqCst);
        result
    };
    let probe = async {
        finishes_without_waiting(&pool, leave_pid, &done).await;
    };
    let (result, ()) = tokio::join!(dispatch_future, probe);
    let busy = result.expect_err("uncommitted leave must make dispatch fallback retryable");
    assert!(
        canterlot_hub::dberr::describe(&busy).is_unavailable(),
        "dispatch busy must be retryable: {busy:?}"
    );
    let pending_model: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        pending_model.as_deref(),
        Some(model_out),
        "rolled back revalidation keeps pending model"
    );
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "queued");
    let rejected_events: i64 = sqlx::query_scalar(
        "select count(*) from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload ? 'rejected'",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_one(&pool)
    .await?;
    assert_eq!(rejected_events, 0, "busy fallback emits no rejection");
    let withdrawals: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='withdraw_input'",
    )
    .bind(moving)
    .fetch_one(&pool)
    .await?;
    assert_eq!(withdrawals, 0);
    assert!(!has_weekly(
        &queue_holds(&pool, moving).await,
        "codex",
        "owner"
    ));

    barrier.rollback().await?;
    let _effect = leave_task.await??;
    let outcome = dispatch_next(&pool, moving, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        ..
    } = outcome
    else {
        panic!("expected dispatch after leave, got {outcome:?}");
    };
    assert_eq!(attempt, 1, "failed attempt did not consume dispatch");
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert!(
        payload.get("settings").is_none(),
        "dispatch carries confirmed model without rejected pending settings: {payload}"
    );
    let pending_after: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert!(pending_after.is_none());
    let rejected_event: Option<Value> = sqlx::query_scalar(
        "select payload from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload ? 'rejected'
          order by scope_seq desc limit 1",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_optional(&pool)
    .await?;
    let rejected_event = rejected_event.expect("revalidation rejection event");
    assert_eq!(
        rejected_event["rejected"]["keys"],
        serde_json::json!(["model"])
    );
    assert_eq!(rejected_event["rejected"]["reason"], "settings_unavailable");
    assert!(
        !has_weekly(&queue_holds(&pool, moving).await, "codex", "owner"),
        "revalidated confirmed model has no stale reserve hold"
    );
    assert!(
        !has_weekly(&queue_holds(&pool, sibling).await, "codex", "owner"),
        "leave cleared sibling hold"
    );
    Ok(())
}

/// Настоящий путь CJ-журнала: отказ настроек под очередью получает Busy (а не
/// Database и не стоп журнала) после внутренних повторов, курсор и событие не
/// фиксируются; после выхода из резерва тот же пакет применяется один раз.
async fn journal_settings_rejection_busy_retries_without_stop_or_missed_cursor(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_out = "openai/gpt-6.1";
    prepare_pi_machine(&pool, seed.owner_id, seed.machine_id, &[model_a, model_out]).await;
    let moving = seed.conversation_id;
    set_pi_model(&pool, moving, model_a).await;
    start_live(&pool, seed.owner_id, moving).await;
    let sibling = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    set_pi_model(&pool, sibling, model_a).await;
    let now = persisted_time(&pool, moving).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    conversations::change_settings(
        &pool,
        seed.owner_id,
        moving,
        "journal-fallback-select-out",
        SettingsPatch {
            model: Some(model_out.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    let input = submit(&pool, &seed).await;
    let (command, attempt) = dispatch(&pool, moving).await;
    assert_eq!(attempt, 1);
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command)
        .fetch_one(&pool)
        .await?;
    assert_eq!(payload["settings"]["model"], model_out);
    sqlx::query(
        "update provider_limits set weekly_low_count=2
          where provider='codex' and account='owner'",
    )
    .execute(&pool)
    .await?;

    let journal = Uuid::now_v7();
    let records = JournalRecords {
        journal_id: journal.to_string(),
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(Body::InputRejected(
                    canterlot_proto::worker::v1::InputRejected {
                        command_id: command.to_string(),
                        dispatch_attempt: 1,
                        reason: "settings_unavailable".into(),
                    },
                )),
            }),
        }],
    };
    let mut barrier = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(sibling)
        .fetch_one(&mut *barrier)
        .await?;
    let barrier_pid = pid(&mut barrier).await;
    let owner = seed.owner_id;
    let pool_leave = pool.clone();
    let at = now + TimeDelta::seconds(1);
    let leave_task = tokio::spawn(async move {
        let mut tx = pool_leave.begin().await?;
        let effect = crunch::apply_weekly_rule_in_tx(
            &mut tx,
            owner,
            "codex",
            "owner",
            &LimitsConfig::default(),
            at,
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok::<crunch::WeeklyEffect, sqlx::Error>(effect)
    });
    waiting_behind(&pool, barrier_pid, 1).await;

    let ingest = Ingest::new(pool.clone());
    let first = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &records,
        )
        .await;
    assert!(
        matches!(first, Err(IngestError::Busy)),
        "receipt retry must be classified as Busy, got {first:?}"
    );
    let cursor: i64 = sqlx::query_scalar(
        "select coalesce((select committed_seq from journal_cursors where journal_id=$1), 0)",
    )
    .bind(journal)
    .fetch_one(&pool)
    .await?;
    assert_eq!(cursor, 0, "busy batch must not advance cursor");
    let stops: i64 = sqlx::query_scalar("select count(*) from journal_stops where journal_id=$1")
        .bind(journal)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stops, 0, "busy retry must not stop journal");
    let pending_model: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pending_model.as_deref(), Some(model_out));
    let (delivery_state, result): (String, Option<Value>) =
        sqlx::query_as("select delivery_state, result from commands where id=$1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(delivery_state, "pending");
    assert!(result.is_none(), "receipt must not apply early");
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "dispatched");
    let rejected_events: i64 = sqlx::query_scalar(
        "select count(*) from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload ? 'rejected'",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_one(&pool)
    .await?;
    assert_eq!(rejected_events, 0, "busy retry emits no rejection");
    assert!(!has_weekly(
        &queue_holds(&pool, moving).await,
        "codex",
        "owner"
    ));

    barrier.rollback().await?;
    let _effect = leave_task.await??;
    let applied = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &records,
        )
        .await?;
    assert_eq!(applied, IngestOutcome::Committed { up_to_seq: 1 });
    let cursor: i64 =
        sqlx::query_scalar("select committed_seq from journal_cursors where journal_id=$1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cursor, 1);
    let rejected_event: Option<Value> = sqlx::query_scalar(
        "select payload from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload ? 'rejected'",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_optional(&pool)
    .await?;
    let rejected_event = rejected_event.expect("settings rejection event applied");
    assert_eq!(rejected_event["rejected"]["reason"], "settings_unavailable");
    assert_eq!(
        rejected_event["rejected"]["keys"],
        serde_json::json!(["model"])
    );
    let pending_after: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await?;
    assert!(pending_after.is_none());
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "rejected");
    assert!(
        !has_weekly(&queue_holds(&pool, moving).await, "codex", "owner"),
        "applied receipt after leave leaves no stale hold"
    );
    let replay = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &records,
        )
        .await?;
    assert_eq!(replay, IngestOutcome::Committed { up_to_seq: 1 });
    let events_after_replay: i64 = sqlx::query_scalar(
        "select count(*) from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload ? 'rejected'",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_one(&pool)
    .await?;
    assert_eq!(events_after_replay, 1, "same batch is applied once");
    Ok(())
}

/// Подготовка старого резерва перечитывает авторитетный срок под замком пары
/// и модель/привязку/удержание под замком очереди; любой дрейф откатывает
/// приготовленный эпизод, не трогая чужой эпизод и не выдавая разрешение.
async fn reserve_prepare_rechecks_locked_state_and_rolls_back(pool: PgPool) -> TestResult {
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
    sqlx::query("update conversations set model='synthetic-small' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset_one = now + TimeDelta::days(2);
    let reset_two = now + TimeDelta::days(3);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=excluded.updated_at",
    )
    .bind(reset_one)
    .bind(now)
    .execute(&pool)
    .await?;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(seed.conversation_id)
        .bind(serde_json::json!([{
            "reason": "weekly_reserve",
            "provider": "claude",
            "account": "owner",
            "resets_at": reset_one.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        }]))
        .execute(&pool)
        .await?;

    // Существующий активный эпизод: смена срока под замком пары не должна его
    // закрыть или пересоздать, подготовка отказывает.
    let episode_id = Uuid::now_v7();
    sqlx::query(
        "insert into quota_episodes(id,owner_id,subscription,account,kind,window_kind,
                                    resets_at,config_generation,state,opened_at)
         values($1,$2,'claude','owner','weekly_reserve','weekly',$3,0,'active',$4)",
    )
    .bind(episode_id)
    .bind(seed.owner_id)
    .bind(reset_one)
    .bind(now)
    .execute(&pool)
    .await?;
    let mut barrier = pool.begin().await?;
    sqlx::query(
        "select provider from provider_limits where provider='claude' and account='owner' for update",
    )
    .fetch_one(&mut *barrier)
    .await?;
    let barrier_pid = pid(&mut barrier).await;
    let (owner_id, conversation_id) = (seed.owner_id, seed.conversation_id);
    let task = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            let result =
                crunch::initialize_reserve_episode_in_tx(&mut tx, owner_id, conversation_id, now)
                    .await;
            tx.rollback().await?;
            Ok::<_, sqlx::Error>(result)
        }
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    sqlx::query(
        "update provider_limits
            set weekly_resets_at=$1, weekly_reserve_resets_at=$1, weekly_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(reset_two)
    .bind(now)
    .execute(&mut *barrier)
    .await?;
    barrier.commit().await?;
    let result = task.await??;
    assert!(matches!(result, Err(CrunchError::InvalidState)));
    let (state, resets): (String, Option<DateTime<Utc>>) =
        sqlx::query_as("select state, resets_at from quota_episodes where id=$1")
            .bind(episode_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, "active");
    assert_eq!(resets, Some(reset_one));
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes where owner_id=$1 and kind='weekly_reserve'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes, 1, "no unrelated episode rotation");
    sqlx::query("delete from quota_episodes where id=$1")
        .bind(episode_id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "update provider_limits
            set weekly_resets_at=$1, weekly_reserve_resets_at=$1, weekly_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(reset_one)
    .bind(now)
    .execute(&pool)
    .await?;

    // Очередь и эффективная модель сменились до возврата доказательства: созданный
    // в подготовке эпизод откатывается, разрешения и изменений не остаётся.
    let mut barrier = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(seed.conversation_id)
        .fetch_one(&mut *barrier)
        .await?;
    let barrier_pid = pid(&mut barrier).await;
    let (owner_id, conversation_id) = (seed.owner_id, seed.conversation_id);
    let task = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            let result =
                crunch::initialize_reserve_episode_in_tx(&mut tx, owner_id, conversation_id, now)
                    .await;
            tx.rollback().await?;
            Ok::<_, sqlx::Error>(result)
        }
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    sqlx::query("update conversations set model='synthetic-large' where id=$1")
        .bind(seed.conversation_id)
        .execute(&mut *barrier)
        .await?;
    barrier.commit().await?;
    let result = task.await??;
    assert!(matches!(result, Err(CrunchError::InvalidState)));
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes where owner_id=$1 and kind='weekly_reserve'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes, 0, "rollback removes the prepared episode");
    let grants: i64 =
        sqlx::query_scalar("select count(*) from quota_reserve_grants where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(grants, 0);
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_none());
    Ok(())
}

/// Расход перепроверяет срок уже после ожидания замка пары: время запроса,
/// снятое до блокировки, не даёт потратить истёкший резерв.
async fn spend_revalidates_expiry_after_lock_wait(pool: PgPool) -> TestResult {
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
    let anchor = persisted_time(&pool, seed.conversation_id).await;
    let requested_now = anchor - TimeDelta::days(1);
    let reset = anchor - TimeDelta::milliseconds(1);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,updated_at=$2",
    )
    .bind(reset)
    .bind(anchor)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        requested_now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    let episode_id = proof.episode_id;

    let mut barrier = pool.begin().await?;
    sqlx::query(
        "select provider from provider_limits where provider='claude' and account='owner' for update",
    )
    .fetch_one(&mut *barrier)
    .await?;
    let barrier_pid = pid(&mut barrier).await;
    let (owner_id, conversation_id) = (seed.owner_id, seed.conversation_id);
    let task = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            let outcome = crunch::spend_reserve_for_hold_in_tx(
                &mut tx,
                owner_id,
                conversation_id,
                &proof,
                requested_now,
                Uuid::now_v7(),
            )
            .await;
            if outcome.is_ok() {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            Ok::<_, sqlx::Error>(outcome)
        }
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    barrier.commit().await?;
    let outcome = task.await??;
    let outcome_debug = format!("{outcome:?}");
    assert!(
        matches!(outcome, Err(CrunchError::InvalidState)),
        "expired reserve must be refused after waiting for the pair lock: {outcome_debug}"
    );
    let grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(seed.owner_id)
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(grants, 0);
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));
    let episode_state: String = sqlx::query_scalar("select state from quota_episodes where id=$1")
        .bind(episode_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(episode_state, "active");
    Ok(())
}

/// Расход ждёт замок строки разговора после замка очереди и после него
/// перепроверяет время, сохраняя исходное время переноса уведомления.
async fn spend_rechecks_after_conversation_lock_and_keeps_notification_time(
    pool: PgPool,
) -> TestResult {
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
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "claude", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "claude", "owner", now).await;
    let proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    let notification = Uuid::now_v7();
    let requested_now = now + TimeDelta::seconds(5);
    let future_run = now + TimeDelta::hours(2);
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'session_task',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(notification)
    .bind(seed.owner_id)
    .bind(seed.conversation_id)
    .bind(future_run)
    .bind(serde_json::json!({"action": "event"}))
    .bind(now)
    .execute(&pool)
    .await?;

    let mut barrier = pool.begin().await?;
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(seed.conversation_id)
        .fetch_one(&mut *barrier)
        .await?;
    let barrier_pid = pid(&mut barrier).await;
    let (owner_id, conversation_id) = (seed.owner_id, seed.conversation_id);
    let task = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            let outcome = crunch::spend_reserve_for_hold_in_tx(
                &mut tx,
                owner_id,
                conversation_id,
                &proof,
                requested_now,
                Uuid::now_v7(),
            )
            .await;
            if outcome.is_ok() {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            Ok::<_, sqlx::Error>(outcome)
        }
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    barrier.commit().await?;
    let outcome = task.await??;
    assert_eq!(outcome?, SpendOutcome::Continued);
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_some());
    let run_at: DateTime<Utc> = sqlx::query_scalar("select run_at from scheduled_jobs where id=$1")
        .bind(notification)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        run_at, requested_now,
        "notification scheduling keeps the original request time"
    );
    Ok(())
}

/// Полное исчерпание, пришедшее между выдачей разрешения и первым захватом, не
/// открывается этим разрешением ни до, ни после задания правила. Короткое окно
/// тоже не оставляет постоянного удержания: после его очистки ввод проходит.
async fn full_window_before_claim_rejects_grant_before_and_after_rule(pool: PgPool) -> TestResult {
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
    let sibling = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    for conversation in [seed.conversation_id, sibling] {
        sqlx::query(
            "update conversations
                set harness='synthetic', model='synthetic-small', effort='low', crunch_enabled=true
              where id=$1",
        )
        .bind(conversation)
        .execute(&pool)
        .await?;
        start_live(&pool, seed.owner_id, conversation).await;
    }
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "claude", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "claude", "owner", now).await;
    assert!(has_weekly(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner"
    ));
    assert!(has_weekly(
        &queue_holds(&pool, sibling).await,
        "claude",
        "owner"
    ));

    let proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(1),
        )
        .await,
        SpendOutcome::Continued
    );
    let grant = active_grant_id(&pool, seed.owner_id, seed.conversation_id)
        .await
        .expect("reserve grant");
    let input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);

    // До задания правила: полное недельное окно с тем же сроком сброса.
    sqlx::query(
        "update provider_limits set weekly_used_permille=1000
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await?;
    assert!(
        outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
            .await?
            .is_none(),
        "full weekly window must reject the frozen claim"
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 0, "refused claim must not stamp");
    let (state, claimed_at, result): (String, Option<DateTime<Utc>>, Value) = sqlx::query_as(
        "select delivery_state, dispatch_claimed_at, result from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, "held");
    assert!(claimed_at.is_none());
    assert_eq!(result["reason"], "quota_hold");
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "queued");
    let slot: String =
        sqlx::query_scalar("select run_slot from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(slot, "free");
    assert_eq!(
        active_grant_id(&pool, seed.owner_id, seed.conversation_id).await,
        Some(grant),
        "the existing grant stays but is inert while the window is full"
    );

    // После задания правила повторные обходы не создают попыток и событий.
    run_weekly_rule(
        &pool,
        seed.owner_id,
        "claude",
        "owner",
        now + TimeDelta::seconds(2),
    )
    .await;
    assert!(
        !has_weekly(
            &queue_holds(&pool, seed.conversation_id).await,
            "claude",
            "owner"
        ),
        "the rule still skips the granted conversation"
    );
    assert_eq!(
        active_grant_id(&pool, seed.owner_id, seed.conversation_id).await,
        Some(grant)
    );
    let before: (i32, i32, String) = sqlx::query_as(
        "select dispatch_attempt, proven_unsent_through, delivery_state
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    let events_before: i64 = sqlx::query_scalar("select count(*) from events where scope=$1")
        .bind(format!("conversation:{}", seed.conversation_id))
        .fetch_one(&pool)
        .await?;
    for _ in 0..2 {
        let outcome = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
        assert!(
            matches!(outcome, DispatchOutcome::Blocked(_)),
            "full window must block the sweep without a new attempt: {outcome:?}"
        );
    }
    let after: (i32, i32, String) = sqlx::query_as(
        "select dispatch_attempt, proven_unsent_through, delivery_state
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(after, before, "no attempt or delivery churn while full");
    let events_after: i64 = sqlx::query_scalar("select count(*) from events where scope=$1")
        .bind(format!("conversation:{}", seed.conversation_id))
        .fetch_one(&pool)
        .await?;
    assert_eq!(events_after, events_before, "no event churn while full");
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 0);
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "queued");
    let slot: String =
        sqlx::query_scalar("select run_slot from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(slot, "free");

    let sibling_holds = queue_holds(&pool, sibling).await;
    assert!(has_weekly(&sibling_holds, "claude", "owner"));
    assert!(
        active_grant_id(&pool, seed.owner_id, sibling)
            .await
            .is_none()
    );
    assert!(
        !sibling_holds.iter().any(|hold| matches!(
            hold,
            canterlot_hub::model::HoldReason::QuotaExhausted { .. }
        )),
        "a refused claim must not add a permanent numeric hold: {sibling_holds:?}"
    );

    // Короткое пятичасовое окно полно при свободной неделе: обход заблокирован
    // без новой попытки и без удержания, а после очистки окна ввод проходит один раз.
    sqlx::query(
        "update provider_limits
            set weekly_used_permille=960, five_hour_used_permille=1000,
                five_hour_resets_at=$1, five_hour_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let short = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(short, DispatchOutcome::Blocked(_)),
        "a full five-hour window must block the sweep: {short:?}"
    );
    let after_short: (i32, String) =
        sqlx::query_as("select dispatch_attempt, delivery_state from commands where id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(after_short, (before.0, "held".into()));
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(
        !holds.iter().any(|hold| matches!(
            hold,
            canterlot_hub::model::HoldReason::QuotaExhausted { .. }
        )),
        "the refusal must not leave a permanent numeric hold: {holds:?}"
    );

    sqlx::query(
        "update provider_limits set five_hour_used_permille=0
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await?;
    let clear = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: clear_command,
        attempt: clear_attempt,
        ..
    } = clear
    else {
        panic!("expected one dispatch after the window clears, got {clear:?}");
    };
    assert_eq!(clear_command, command_id);
    assert_eq!(clear_attempt, 2, "cleared window resumes exactly once");
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("cleared windows admit the grant again");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, i32) = sqlx::query_as(
        "select subscription, sent_model, dispatch_attempt
           from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment, ("claude".into(), "synthetic-small".into(), 2));
    let next = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        !matches!(next, DispatchOutcome::Dispatched { .. }),
        "a claimed input must not dispatch again: {next:?}"
    );
    let attempts: i32 = sqlx::query_scalar("select dispatch_attempt from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(attempts, 2);
    Ok(())
}

/// Полное окно Fable не закрывает Opus на той же паре: показанное доказательство
/// Opus по-прежнему тратится и захватывается, а Fable остаётся заблокирован.
async fn fable_full_window_keeps_other_model_grant_and_claim_usable(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness(
            "synthetic",
            "claude",
            "owner",
            &["claude-opus-4-8", "claude-fable-5"],
        )],
    )
    .await;
    let fable = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    for (conversation, model) in [
        (seed.conversation_id, "claude-opus-4-8"),
        (fable, "claude-fable-5"),
    ] {
        sqlx::query(
            "update conversations
                set harness='synthetic', model=$2, effort='low', crunch_enabled=true
              where id=$1",
        )
        .bind(conversation)
        .bind(model)
        .execute(&pool)
        .await?;
        start_live(&pool, seed.owner_id, conversation).await;
    }
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "claude", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "claude", "owner", now).await;
    let opus_proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    let fable_proof = reserve_proof_for(&pool, seed.owner_id, fable).await;

    sqlx::query(
        "update provider_limits
            set weekly_fable_used_permille=1000, weekly_fable_resets_at=$1,
                weekly_fable_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;

    let mut conn = pool.acquire().await?;
    let opus_view = crunch::reserve_hold_view_in_tx(
        &mut conn,
        seed.owner_id,
        seed.conversation_id,
        &LimitsConfig::default(),
        now,
    )
    .await?;
    assert_eq!(opus_view.state, crunch::ReserveHoldState::Ready);
    let fable_view = crunch::reserve_hold_view_in_tx(
        &mut conn,
        seed.owner_id,
        fable,
        &LimitsConfig::default(),
        now,
    )
    .await?;
    assert_eq!(fable_view.state, crunch::ReserveHoldState::NotHeld);
    assert!(fable_view.proof.is_none());
    drop(conn);

    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &opus_proof,
            now + TimeDelta::seconds(1),
        )
        .await,
        SpendOutcome::Continued,
        "Fable exhaustion must not invalidate the shown Opus proof"
    );
    let mut tx = pool.begin().await?;
    let refused = crunch::spend_reserve_for_hold_in_tx(
        &mut tx,
        seed.owner_id,
        fable,
        &fable_proof,
        now + TimeDelta::seconds(1),
        Uuid::now_v7(),
    )
    .await;
    tx.rollback().await?;
    assert!(
        matches!(refused, Err(CrunchError::InvalidState)),
        "Fable itself must stay blocked"
    );
    assert!(active_grant_id(&pool, seed.owner_id, fable).await.is_none());

    let _input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("Opus grant admits Opus while Fable is full");
    assert!(claimed.newly_claimed);
    let assignment: (String, String) = sqlx::query_as(
        "select subscription, sent_model from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment, ("claude".into(), "claude-opus-4-8".into()));
    assert!(has_weekly(
        &queue_holds(&pool, fable).await,
        "claude",
        "owner"
    ));
    Ok(())
}

async fn claimed_turn(
    pool: PgPool,
    provider: &str,
) -> Result<(Seed, Uuid, Uuid, i64), Box<dyn std::error::Error + Send + Sync>> {
    let seed = testkit::seed(&pool).await;
    let model = if provider == "pi" {
        "openai-codex/gpt-6.1-sol"
    } else {
        "gpt-6.1"
    };
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness(provider, provider, "owner", &[model])],
    )
    .await;
    sqlx::query(
        "update conversations
            set harness=$3, model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(model)
    .bind(provider)
    .execute(&pool)
    .await?;
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    let _input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("first claim before the reserve");
    assert!(claimed.newly_claimed);
    let execution_id: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&pool)
        .await?;
    let assigned: bool = sqlx::query_scalar("select exists(select 1 from quota_dispatch_assignments
        where command_id=$1 and dispatch_attempt=$2 and execution_id=$3 and execution_generation=$4
        and conversation_id=$5 and harness=$6 and sent_model=$7 and subscription='codex' and account='owner')")
        .bind(command_id).bind(attempt).bind(execution_id).bind(generation).bind(seed.conversation_id)
        .bind(provider).bind(model).fetch_one(&pool).await?;
    assert!(assigned);
    Ok((seed, command_id, execution_id, generation))
}

#[tokio::test]
async fn pi_manual_stop_invalidates_offered_proof_during_lock_wait() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, command_id, execution_id, _) = claimed_turn(pool.clone(), "pi").await?;
    let (owner, id) = (seed.owner_id, seed.conversation_id);
    let now = persisted_time(&pool, id).await;
    set_active_weekly_reserve(&pool, "codex", "owner", 960, now + TimeDelta::days(2), now).await;
    run_weekly_rule(&pool, owner, "codex", "owner", now).await;
    let proof = {
        let mut conn = pool.acquire().await?;
        crunch::reserve_hold_view_in_tx(&mut conn, owner, id, &LimitsConfig::default(), now)
            .await?
            .proof
            .expect("valid offer before refusal")
    };

    // Отказ уже записан под замком, но до коммита ещё не виден читателю.
    let mut barrier = pool.begin().await?;
    let holder = pid(&mut barrier).await;
    let effect = limits::on_limit_reached_in_tx(
        &mut barrier,
        owner,
        &ExecutionRef {
            execution_id,
            conversation_id: id,
            machine_id: seed.machine_id,
        },
        &LimitReached {
            execution_id: execution_id.to_string(),
            provider: "pi".into(),
            account: "owner".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: 0,
            input_command_id: command_id.to_string(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(effect, crunch::LimitReachedEffect::Paused);
    let spending = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            let result = crunch::spend_reserve_for_hold_in_tx(
                &mut tx,
                owner,
                id,
                &proof,
                now,
                Uuid::now_v7(),
            )
            .await;
            if result.is_ok() {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            Ok::<_, sqlx::Error>(result)
        }
    });
    waiting_behind(&pool, holder, 1).await;
    barrier.commit().await?;
    let result = spending.await??;
    assert!(
        matches!(result, Err(CrunchError::InvalidState)),
        "stale proof: {result:?}"
    );
    assert_manual_stop(&pool, id).await;
    Ok(())
}

async fn claimed_unknown_reset(
    pool: PgPool,
    provider: &str,
) -> Result<Seed, Box<dyn std::error::Error + Send + Sync>> {
    let (seed, command_id, execution_id, generation) = claimed_turn(pool.clone(), provider).await?;
    let journal = Uuid::now_v7();
    let records = vec![
        JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(Body::JournalOpened(JournalOpened {
                    execution_id: execution_id.to_string(),
                    generation: generation as u64,
                    supervisor_protocol_version: 1,
                })),
            }),
        },
        JournalRecord {
            seq: 2,
            body: Some(RecordBody {
                body: Some(Body::LimitReached(LimitReached {
                    execution_id: execution_id.to_string(),
                    provider: provider.into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: 0,
                    input_command_id: command_id.to_string(),
                    account: "owner".into(),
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
    Ok(seed)
}

async fn assert_manual_stop(pool: &PgPool, id: Uuid) {
    use canterlot_hub::model::PauseReason;
    let pauses: Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        pauses.0,
        vec![PauseReason::LimitReached {
            provider: Some("pi".into()),
            account: "owner".into(),
            window: Some("five_hour".into()),
            resets_at: None,
            unmetered: false,
            model: None
        }]
    );
    let protected: bool = sqlx::query_scalar("select exists(select 1 from go_pi_manual_pauses
        where conversation_id=$1 and account='owner' and window_kind='five_hour' and model='')
        and (select not resume_pending and reserve_override_until is null from conversations where id=$1)
        and not exists(select 1 from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending')
        and not exists(select 1 from quota_reserve_grants where conversation_id=$1)
        and (select count(*) from inputs where conversation_id=$1)=1").bind(id).fetch_one(pool).await.unwrap();
    assert!(protected);
}

async fn pi_manual_stop_blocks_weekly_spend_until_continue(pool: PgPool) -> TestResult {
    let seed = claimed_unknown_reset(pool.clone(), "pi").await?;
    let (owner, id) = (seed.owner_id, seed.conversation_id);
    assert_manual_stop(&pool, id).await;
    assert!(queue_holds(&pool, id).await.is_empty());
    let episodes: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(owner)
        .fetch_one(&pool)
        .await?;
    assert_eq!(episodes, 0);
    let peer = testkit::seed_conversation(&pool, owner, seed.machine_id).await;
    sqlx::query("update conversations set harness='pi',model='openai-codex/gpt-6.1-sol',effort='low',crunch_enabled=true where id=$1").bind(peer).execute(&pool).await?;
    start_live(&pool, owner, peer).await;
    let now = persisted_time(&pool, id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    let episode_id: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='codex' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'
          order by opened_at desc, id desc limit 1",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;

    let later = now + TimeDelta::hours(6);
    let view = |chat| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            crunch::reserve_hold_view_in_tx(&mut conn, owner, chat, &LimitsConfig::default(), later)
                .await
                .unwrap()
        }
    };
    let offered = view(peer).await.proof.expect("independent peer can spend");
    assert_eq!(offered.episode_id, episode_id);
    assert_eq!(
        spend_proof(&pool, owner, peer, &offered, later).await,
        SpendOutcome::Continued
    );

    // Внутренний снимок удержания ещё не даёт права показывать кнопку.
    let proof = reserve_proof_for(&pool, owner, id).await;
    let blocked = view(id).await;
    let mut tx = pool.begin().await?;
    let by_proof =
        crunch::spend_reserve_for_hold_in_tx(&mut tx, owner, id, &proof, later, Uuid::now_v7())
            .await;
    tx.rollback().await?;
    let mut tx = pool.begin().await?;
    let by_episode = crunch::spend_reserve_for_episode_in_tx(
        &mut tx,
        owner,
        id,
        episode_id,
        later,
        Uuid::now_v7(),
    )
    .await;
    tx.commit().await?;
    assert!(
        blocked.state == crunch::ReserveHoldState::NotHeld
            && blocked.proof.is_none()
            && matches!(by_proof, Err(CrunchError::InvalidState))
            && matches!(by_episode, Ok(SpendOutcome::NotHeld)),
        "view={:?} offered={} proof={by_proof:?} episode={by_episode:?}",
        blocked.state,
        blocked.proof.is_some()
    );
    assert_manual_stop(&pool, id).await;
    let mut tx = pool.begin().await?;
    let continued =
        canterlot_hub::delivery::control::continue_queue_in_tx(&mut tx, owner, id, Uuid::now_v7())
            .await
            .unwrap();
    assert_eq!(continued.removed.len(), 1);
    tx.commit().await?;
    let cleared: bool = sqlx::query_scalar(
        "select not exists(select 1 from go_pi_manual_pauses where conversation_id=$1)",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(cleared);
    assert!(has_weekly(&queue_holds(&pool, id).await, "codex", "owner"));
    assert_eq!(active_grant_id(&pool, owner, id).await, None);
    let fresh = view(id).await.proof.expect("continue preserves reserve");
    assert_eq!(fresh.episode_id, episode_id);
    assert_eq!(
        spend_proof(&pool, owner, id, &fresh, later).await,
        SpendOutcome::Continued
    );
    Ok(())
}

/// При ошибке чтения лимитов после отказа Codex может не знать срок сброса.
async fn codex_unknown_reset_hold_blocks_reserve_until_verified_release(
    pool: PgPool,
) -> TestResult {
    let seed = claimed_unknown_reset(pool.clone(), "codex").await?;
    let now = persisted_time(&pool, seed.conversation_id).await;
    let retry_at = queue_holds(&pool, seed.conversation_id)
        .await
        .iter()
        .find_map(|hold| match hold {
            canterlot_hub::model::HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                wake_at,
                unmetered: false,
            } if provider == "codex" && account == "owner" && window.as_str() == "five_hour" => {
                Some(*wake_at)
            }
            _ => None,
        })
        .expect("Codex stop creates a five-hour hold");

    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "codex", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "codex", "owner", now).await;
    let episode_id: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='codex' and account='owner'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'
          order by opened_at desc, id desc limit 1",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;

    // Пробуждение ещё не может снять удержание: срок повтора не является сбросом.
    let retry_check = retry_at + TimeDelta::seconds(30);
    let held_proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    let mut tx = pool.begin().await?;
    let proof_refused = crunch::spend_reserve_for_hold_in_tx(
        &mut tx,
        seed.owner_id,
        seed.conversation_id,
        &held_proof,
        retry_check,
        Uuid::now_v7(),
    )
    .await;
    tx.rollback().await?;
    assert!(
        matches!(proof_refused, Err(CrunchError::InvalidState)),
        "a proof-bound spend must also reject the unverified hold"
    );
    let mut conn = pool.acquire().await?;
    let view = crunch::reserve_hold_view_in_tx(
        &mut conn,
        seed.owner_id,
        seed.conversation_id,
        &LimitsConfig::default(),
        retry_check,
    )
    .await?;
    assert_eq!(view.state, crunch::ReserveHoldState::NotHeld);
    assert!(view.proof.is_none());
    drop(conn);
    let mut tx = pool.begin().await?;
    let refused = crunch::spend_reserve_for_episode_in_tx(
        &mut tx,
        seed.owner_id,
        seed.conversation_id,
        episode_id,
        retry_check,
        Uuid::now_v7(),
    )
    .await;
    tx.rollback().await?;
    assert!(
        matches!(refused, Ok(SpendOutcome::NotHeld)),
        "an unverified text-only hold must not be spent through: {refused:?}"
    );
    let grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants where conversation_id=$1 and revoked_at is null",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(grants, 0);

    let (job_id, payload, attempts, run_at): (Uuid, Value, i32, DateTime<Utc>) = sqlx::query_as(
        "select id, payload, attempts, run_at from scheduled_jobs
              where conversation_id=$1 and kind='wake' and state='pending'
              order by created_at, id limit 1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(payload["provider"], "codex");
    assert!(payload["resets_at"].is_null());
    let mut tx = pool.begin().await?;
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: job_id,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(seed.conversation_id),
            run_at,
            payload: payload.clone(),
            attempts,
        },
        &LimitsConfig::default(),
        retry_check,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(
        matches!(outcome, crunch::JobOutcome::Retry { .. }),
        "the wake must still retry verification, got {outcome:?}"
    );
    assert!(has_quota(
        &queue_holds(&pool, seed.conversation_id).await,
        "codex",
        "owner",
        "five_hour"
    ));

    // Штатное снятие по часам после окна непроверенного сброса.
    let release_at = retry_at + TimeDelta::seconds(1200);
    let (job_id, payload, attempts, run_at): (Uuid, Value, i32, DateTime<Utc>) = sqlx::query_as(
        "select id, payload, attempts, run_at from scheduled_jobs
              where conversation_id=$1 and kind='wake' and state='pending'
              order by created_at, id limit 1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: job_id,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(seed.conversation_id),
            run_at,
            payload,
            attempts,
        },
        &LimitsConfig::default(),
        release_at,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(
        matches!(outcome, crunch::JobOutcome::Done(_)),
        "the clock release must finish the wake, got {outcome:?}"
    );
    assert!(!has_quota(
        &queue_holds(&pool, seed.conversation_id).await,
        "codex",
        "owner",
        "five_hour"
    ));
    let mut conn = pool.acquire().await?;
    let view = crunch::reserve_hold_view_in_tx(
        &mut conn,
        seed.owner_id,
        seed.conversation_id,
        &LimitsConfig::default(),
        release_at,
    )
    .await?;
    assert_eq!(view.state, crunch::ReserveHoldState::Ready);
    drop(conn);
    let fresh = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &fresh,
            release_at + TimeDelta::seconds(1),
        )
        .await,
        SpendOutcome::Continued
    );
    Ok(())
}

/// Явная подготовка не коммитит эпизод, если под замками фактическое время уже
/// прошло срок сброса, хотя время запроса было раньше. Ошибка не кешируется и
/// после настоящего будущего срока тот же ключ работает.
async fn prepare_rejects_bootstrap_expired_after_lock_wait(pool: PgPool) -> TestResult {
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
    sqlx::query("update conversations set model='synthetic-small' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    let anchor = persisted_time(&pool, seed.conversation_id).await;
    let reset = anchor - TimeDelta::hours(1);
    let requested_now = reset - TimeDelta::minutes(1);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,updated_at=$2",
    )
    .bind(reset)
    .bind(anchor)
    .execute(&pool)
    .await?;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(seed.conversation_id)
        .bind(serde_json::json!([{
            "reason": "weekly_reserve",
            "provider": "claude",
            "account": "owner",
            "resets_at": reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        }]))
        .execute(&pool)
        .await?;

    let mut barrier = pool.begin().await?;
    sqlx::query(
        "select provider from provider_limits where provider='claude' and account='owner' for update",
    )
    .fetch_one(&mut *barrier)
    .await?;
    let barrier_pid = pid(&mut barrier).await;
    let (owner_id, conversation_id) = (seed.owner_id, seed.conversation_id);
    let task = tokio::spawn({
        let pool = pool.clone();
        async move {
            crunch::prepare_reserve(
                &pool,
                owner_id,
                conversation_id,
                "prepare-stale-window",
                &LimitsConfig::default(),
                requested_now,
                Uuid::now_v7(),
            )
            .await
        }
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    barrier.commit().await?;
    let result = task.await?;
    assert!(
        matches!(result, Err(CrunchError::InvalidState)),
        "an expired bootstrap must be refused after the lock wait"
    );
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes where owner_id=$1 and kind='weekly_reserve'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes, 0, "no expired episode is committed");
    let grants: i64 =
        sqlx::query_scalar("select count(*) from quota_reserve_grants where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(grants, 0);
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(override_until.is_none());
    let cached: i64 = sqlx::query_scalar(
        "select count(*) from idempotency_keys where owner_id=$1 and key='prepare-stale-window'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(cached, 0, "a failed preparation caches no Ready response");

    // Повтор с тем же ключом после срока тоже отказывает и ничего не кеширует.
    let retry = crunch::prepare_reserve(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "prepare-stale-window",
        &LimitsConfig::default(),
        anchor,
        Uuid::now_v7(),
    )
    .await;
    assert!(matches!(retry, Err(CrunchError::InvalidState)));
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes where owner_id=$1 and kind='weekly_reserve'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes, 0);

    // Настоящее будущее окно с тем же ключом работает: прежняя ошибка не записана.
    let future = anchor + TimeDelta::days(2);
    sqlx::query(
        "update provider_limits
            set weekly_resets_at=$1, weekly_reserve_resets_at=$1, weekly_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(future)
    .bind(anchor)
    .execute(&pool)
    .await?;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(seed.conversation_id)
        .bind(serde_json::json!([{
            "reason": "weekly_reserve",
            "provider": "claude",
            "account": "owner",
            "resets_at": future.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        }]))
        .execute(&pool)
        .await?;
    let prepared = crunch::prepare_reserve(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "prepare-stale-window",
        &LimitsConfig::default(),
        anchor,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(prepared.state, crunch::ReserveHoldState::Ready);
    let episode_id = prepared.proof.as_ref().expect("ready proof").episode_id;
    let replay = crunch::prepare_reserve(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "prepare-stale-window",
        &LimitsConfig::default(),
        anchor + TimeDelta::seconds(5),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(replay.state, crunch::ReserveHoldState::Ready);
    assert_eq!(
        replay.proof.as_ref().expect("replayed proof").episode_id,
        episode_id
    );
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes where owner_id=$1 and kind='weekly_reserve'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes, 1);
    Ok(())
}

/// Полное окно, пришедшее после разрешённой выдачи, блокирует первый захват
/// независимо от задания правила: это отдельный от пре-диспетчерского стража путь.
async fn full_window_after_permitted_dispatch_blocks_first_claim(pool: PgPool) -> TestResult {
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
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    set_active_weekly_reserve(&pool, "claude", "owner", 960, reset, now).await;
    run_weekly_rule(&pool, seed.owner_id, "claude", "owner", now).await;
    let proof = reserve_proof_for(&pool, seed.owner_id, seed.conversation_id).await;
    assert_eq!(
        spend_proof(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            &proof,
            now + TimeDelta::seconds(1),
        )
        .await,
        SpendOutcome::Continued
    );
    let grant = active_grant_id(&pool, seed.owner_id, seed.conversation_id)
        .await
        .expect("grant");
    let input = submit(&pool, &seed).await;
    let (command_id, attempt) = dispatch(&pool, seed.conversation_id).await;
    assert_eq!(attempt, 1);

    // Чтение стало полным уже после разрешённой выдачи, но до первого захвата.
    sqlx::query(
        "update provider_limits set weekly_used_permille=1000
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await?;
    assert!(
        outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
            .await?
            .is_none(),
        "the authoritative first claim must refuse the frozen input"
    );
    let (state, claimed_at, result, attempt_after): (String, Option<DateTime<Utc>>, Value, i32) =
        sqlx::query_as(
            "select delivery_state, dispatch_claimed_at, result, dispatch_attempt
               from commands where id=$1",
        )
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "held");
    assert!(claimed_at.is_none());
    assert_eq!(result["reason"], "quota_hold");
    assert_eq!(attempt_after, 1);
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 0);
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "queued");
    assert_eq!(
        active_grant_id(&pool, seed.owner_id, seed.conversation_id).await,
        Some(grant)
    );
    Ok(())
}

/// Обычный ручной ввод без резерва и без разрешения не получает нового численного
/// запрета: прежняя политика касается только расхода недельного резерва.
async fn manual_full_stale_windows_keep_owner_input(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let kimi = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![
            harness("synthetic", "claude", "owner", &["synthetic-small"]),
            harness("pi", "pi", "owner", &["kimi-coding/k3"]),
        ],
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
    sqlx::query(
        "update conversations
            set harness='pi', model='kimi-coding/k3', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(kimi)
    .execute(&pool)
    .await?;
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    start_live(&pool, seed.owner_id, kimi).await;
    let now = persisted_time(&pool, seed.conversation_id).await;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     five_hour_used_permille,five_hour_resets_at,
                                     five_hour_observed_at,updated_at)
         values('claude','owner',1000,null,$1,false,1000,null,$1,$1)
         on conflict(provider,account) do update set
           weekly_used_permille=1000,weekly_resets_at=null,weekly_observed_at=$1,
           weekly_reserve_active=false,five_hour_used_permille=1000,
           five_hour_resets_at=null,five_hour_observed_at=$1,updated_at=$1",
    )
    .bind(now - TimeDelta::hours(1))
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_reserve_active,
                                     five_hour_used_permille,five_hour_resets_at,
                                     five_hour_observed_at,updated_at)
         values('kimi','owner',false,1000,null,$1,$1)
         on conflict(provider,account) do update set
           weekly_reserve_active=false,five_hour_used_permille=1000,
           five_hour_resets_at=null,five_hour_observed_at=$1,updated_at=$1",
    )
    .bind(now - TimeDelta::hours(1))
    .execute(&pool)
    .await?;

    for (conversation, model) in [
        (seed.conversation_id, "synthetic-small"),
        (kimi, "kimi-coding/k3"),
    ] {
        let local = Seed {
            owner_id: seed.owner_id,
            machine_id: seed.machine_id,
            conversation_id: conversation,
        };
        let _input = submit(&pool, &local).await;
        let (command_id, attempt) = dispatch(&pool, conversation).await;
        assert_eq!(attempt, 1);
        let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
            .await?
            .expect("manual owner input keeps its previous admission");
        assert!(claimed.newly_claimed);
        let assignment: (String, String) = sqlx::query_as(
            "select subscription, sent_model from quota_dispatch_assignments where command_id=$1",
        )
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            assignment,
            (
                if model.starts_with("kimi") {
                    "kimi"
                } else {
                    "claude"
                }
                .into(),
                model.into()
            )
        );
    }
    Ok(())
}

/// Смена Fable→Opus на той же паре снимает только недельное удержание Fable,
/// оставляет удержание Fable у соседа и не трогает обычные паузы.
async fn fable_hold_is_removed_on_same_account_model_switch_to_opus(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let sibling = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    report(
        &pool,
        seed.owner_id,
        seed.machine_id,
        vec![harness(
            "synthetic",
            "claude",
            "owner",
            &["claude-fable-5", "claude-opus-4-8"],
        )],
    )
    .await;
    sqlx::query(
        "update machine_harnesses
            set settings_midsession=true, settings_midsession_effort=true, models=$2
          where machine_id=$1 and harness='synthetic'",
    )
    .bind(seed.machine_id)
    .bind(serde_json::json!([
        {"id": "claude-fable-5", "title": "Fable", "efforts": ["low", "high"]},
        {"id": "claude-opus-4-8", "title": "Opus", "efforts": ["low", "high"]}
    ]))
    .execute(&pool)
    .await?;
    for conversation in [seed.conversation_id, sibling] {
        sqlx::query(
            "update conversations
                set harness='synthetic', model='claude-fable-5', effort='low', crunch_enabled=true
              where id=$1",
        )
        .bind(conversation)
        .execute(&pool)
        .await?;
        start_live(&pool, seed.owner_id, conversation).await;
    }
    let now = persisted_time(&pool, seed.conversation_id).await;
    let reset = now + TimeDelta::days(2);
    let _input = submit(&pool, &seed).await;
    let (command_id, _) = dispatch(&pool, seed.conversation_id).await;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("first Fable claim");
    assert!(claimed.newly_claimed);
    let execution_id: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&pool)
        .await?;
    let journal = Uuid::now_v7();
    let records = vec![
        JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(Body::JournalOpened(JournalOpened {
                    execution_id: execution_id.to_string(),
                    generation: generation as u64,
                    supervisor_protocol_version: 1,
                })),
            }),
        },
        JournalRecord {
            seq: 2,
            body: Some(RecordBody {
                body: Some(Body::LimitReached(LimitReached {
                    execution_id: execution_id.to_string(),
                    provider: "claude".into(),
                    window: LimitWindow::WeeklyFable as i32,
                    resets_at_ms: reset.timestamp_millis() as u64,
                    input_command_id: command_id.to_string(),
                    account: "owner".into(),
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
    assert!(has_quota(
        &queue_holds(&pool, seed.conversation_id).await,
        "claude",
        "owner",
        "weekly_fable"
    ));
    executions::set_state(
        &pool,
        execution_id,
        canterlot_hub::model::ExecutionState::Stopping,
        None,
        Uuid::now_v7(),
    )
    .await?;
    executions::set_state(
        &pool,
        execution_id,
        canterlot_hub::model::ExecutionState::Stopped,
        Some("user_stop"),
        Uuid::now_v7(),
    )
    .await?;
    receipts::apply_input_receipt(&pool, command_id, 1, InputReceipt::Accepted, Uuid::now_v7())
        .await?;
    start_live(&pool, seed.owner_id, seed.conversation_id).await;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(sibling)
        .bind(serde_json::json!([{
            "reason": "quota_exhausted",
            "provider": "claude",
            "account": "owner",
            "window": "weekly_fable",
            "wake_at": reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        }]))
        .execute(&pool)
        .await?;
    let _second = submit(&pool, &seed).await;
    assert!(
        matches!(
            dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?,
            DispatchOutcome::Blocked(_)
        ),
        "a Fable conversation stays blocked by its Fable hold"
    );

    conversations::change_settings(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        "fable-to-opus",
        SettingsPatch {
            model: Some("claude-opus-4-8".into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await?;
    let holds = queue_holds(&pool, seed.conversation_id).await;
    assert!(
        !has_quota(&holds, "claude", "owner", "weekly_fable"),
        "the Fable-only hold must not follow Opus: {holds:?}"
    );
    // Обычная пауза другого окна не снимается сменой модели.
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(seed.conversation_id)
        .bind(serde_json::json!([{
            "reason": "limit_reached",
            "provider": "claude",
            "account": "owner",
            "window": "five_hour",
            "resets_at": reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "unmetered": false
        }]))
        .execute(&pool)
        .await?;
    let unrelated = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(unrelated, DispatchOutcome::Blocked(_)),
        "an unrelated five-hour pause must still hold: {unrelated:?}"
    );
    sqlx::query("update queue_state set pause_reasons='[]' where conversation_id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    // Пауза самого окна Fable у Opus снимается тем же правилом.
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(seed.conversation_id)
        .bind(serde_json::json!([{
            "reason": "limit_reached",
            "provider": "claude",
            "account": "owner",
            "window": "weekly_fable",
            "resets_at": reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "unmetered": false
        }]))
        .execute(&pool)
        .await?;
    let dispatched = dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: opus_command,
        attempt: opus_attempt,
        ..
    } = dispatched
    else {
        panic!("Opus must be reachable after the Fable hold is gone: {dispatched:?}");
    };
    let pauses: Json<Vec<canterlot_hub::model::PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        pauses.0.is_empty(),
        "the Fable-only pause must not follow Opus: {pauses:?}"
    );
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, opus_command).await)
        .await?
        .expect("Opus claim");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, i32) = sqlx::query_as(
        "select subscription, sent_model, dispatch_attempt
           from quota_dispatch_assignments where command_id=$1",
    )
    .bind(opus_command)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        assignment,
        ("claude".into(), "claude-opus-4-8".into(), opus_attempt)
    );

    let _sibling_input = submit(
        &pool,
        &Seed {
            owner_id: seed.owner_id,
            machine_id: seed.machine_id,
            conversation_id: sibling,
        },
    )
    .await;
    let sibling_outcome = dispatch_next(&pool, sibling, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(sibling_outcome, DispatchOutcome::Blocked(_)),
        "a Fable sibling keeps its own Fable hold: {sibling_outcome:?}"
    );
    assert!(has_quota(
        &queue_holds(&pool, sibling).await,
        "claude",
        "owner",
        "weekly_fable"
    ));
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
        bare_timestamp_never_authorizes_and_pending_proof_survives_promotion,
        threshold_hysteresis_and_exit_reentry_rotate_proof,
        locked_verified_wake_skipped_by_reconcile_is_stale_after_aba,
        stale_wake_keeps_other_reason_and_newer_hold,
        machine_report_scopes_relabel_prefixes_and_remote_source,
        same_pair_model_change_rebinds_quota_hold_and_keeps_resume_isolated,
        old_verified_timer_does_not_spend_new_resume_after_aba,
        legacy_no_model_typed_reserve_consistent_through_claim,
        reserve_reset_correction_and_upgrade_bootstrap,
        reserve_grant_for_other_model_does_not_authorize_frozen_claim,
        frozen_claim_after_aba_requires_renewed_grant,
        observed_weekly_rollover_blocks_grant_at_claim_without_rule,
        observed_weekly_small_correction_keeps_grant_at_claim,
        weekly_rule_entry_races_model_switch_to_outside,
        weekly_rule_exit_races_model_switch_from_outside,
        settings_rejection_fallback_retries_without_stale_reserve,
        pending_revalidation_fallback_at_dispatch_retries_without_stale_hold,
        journal_settings_rejection_busy_retries_without_stop_or_missed_cursor,
        reserve_prepare_rechecks_locked_state_and_rolls_back,
        spend_revalidates_expiry_after_lock_wait,
        spend_rechecks_after_conversation_lock_and_keeps_notification_time,
        full_window_before_claim_rejects_grant_before_and_after_rule,
        full_window_after_permitted_dispatch_blocks_first_claim,
        manual_full_stale_windows_keep_owner_input,
        fable_full_window_keeps_other_model_grant_and_claim_usable,
        fable_hold_is_removed_on_same_account_model_switch_to_opus,
        codex_unknown_reset_hold_blocks_reserve_until_verified_release,
        pi_manual_stop_blocks_weekly_spend_until_continue,
        prepare_rejects_bootstrap_expired_after_lock_wait,
    );
}
