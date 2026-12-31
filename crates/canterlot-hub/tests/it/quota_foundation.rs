//! Основание общей квоты: снимок владельца и чистый определитель, ревизуемые
//! ручные привязки, неизменяемые назначения выдачи, эпизоды, разрешения резерва
//! и проверки пробуждений на настоящей базе хаба.

use canterlot_hub::{
    blocks::ExecutionRef,
    config::LimitsConfig,
    crunch,
    delivery::{
        self, ContentBlock, SubmitInput,
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{self, ApplyOutcome, InputReceipt},
    },
    executions, history,
    ingest::{Ingest, IngestError, IngestOutcome, JournalKind},
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    machine_info,
    model::{ExecutionState, HoldReason, PauseReason},
    outbox,
    quota_identity::{
        BindingAvailability, BindingIdentity, BindingKey, BindingTarget, ConflictReason,
        LegacyReason, ModelEvidence, ProviderGroup, QuotaIdentity, QuotaPair, ReadingState,
        ResolutionOrigin, binding_views, validate_target,
    },
    quota_snapshot::{
        guard_in_tx, load_snapshot_guarded_in_tx, load_snapshot_in_tx, snapshot,
        snapshot_still_current_in_tx,
    },
    quota_store::{
        AssignmentRecord, CommandAssignment, DispatchAssignment, EpisodeKind, GrantValidation,
        QuotaStoreError, ReserveGrantRequest, WakeCheck, WakeRecheckRecord, WakeRecheckRequest,
        bump_binding_generation_in_tx, bump_config_generation_in_tx,
        dispatch_assignment_for_attempt_in_tx, dispatch_assignment_for_command_in_tx,
        ensure_active_episode_in_tx, grant_reserve_in_tx, record_dispatch_assignment_in_tx,
        record_wake_recheck_in_tx, reset_override_in_tx, set_override_in_tx,
        validate_reserve_grant_in_tx, validate_wake_recheck_in_tx,
    },
    runs, testkit,
};
use canterlot_proto::worker::v1::{
    HarnessInfo, InputAccepted, JournalOpened, JournalRecord, JournalRecords, LimitReached,
    LimitWindow, MachineReport, ModelInfo, ModelUsage, RecordBody, RunFinished, record_body::Body,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type DeferredStateRow = (String, Option<Value>, Option<DateTime<Utc>>, String, String);
type BlockedStateRow = (String, Option<Value>, String, String);

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap()
}

/// Синтетическая дата примеров ходов: не зависит от часов машины и не создаёт
/// новых чтений времени в тестах.
fn synthetic_time(offset_seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_900_000_000 + offset_seconds, 0).unwrap()
}

/// Стабильная метка времени, сохранённая фикстурой владельца, для срока в будущем
/// относительно часов приложения.
async fn persisted_owner_time(pool: &PgPool, owner: Uuid) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("select created_at from owners where id=$1")
        .bind(owner)
        .fetch_one(pool)
        .await
}

async fn new_owner(pool: &PgPool) -> Uuid {
    let owner = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    owner
}

async fn new_machine(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into machines(id, owner_id, name) values($1,$2,$3)")
        .bind(id)
        .bind(owner)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn new_conversation(pool: &PgPool, owner: Uuid, machine: Uuid) -> Uuid {
    testkit::seed_conversation(pool, owner, machine).await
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
                efforts: vec!["low".into(), "high".into()],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn report_released(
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

async fn report(pool: &PgPool, owner: Uuid, machine: Uuid, harnesses: Vec<HarnessInfo>) {
    report_released(pool, owner, machine, harnesses).await;
}

async fn binding_generation(
    pool: &PgPool,
    owner: Uuid,
    key: &BindingKey,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select coalesce((select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind=$4 and provider_group=$5), 0)",
    )
    .bind(owner)
    .bind(key.machine_id)
    .bind(&key.harness)
    .bind(key.group.kind())
    .bind(key.group.value())
    .fetch_one(pool)
    .await
}

fn gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "instructions_v1".into()],
    }
}

async fn submit_for(pool: &PgPool, owner: Uuid, conversation: Uuid) -> delivery::SubmittedInput {
    delivery::submit_input(
        pool,
        SubmitInput {
            owner_id: owner,
            conversation_id: conversation,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "input".into(),
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap()
}

async fn command_row(pool: &PgPool, command: Uuid) -> outbox::CommandRow {
    sqlx::query_as::<_, outbox::CommandRow>(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(command)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn live_conversation(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    model: &str,
) -> (Uuid, executions::StartedExecution) {
    let conversation = new_conversation(pool, owner, machine).await;
    sqlx::query(
        "update conversations
            set harness=$2, model=$3, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(conversation)
    .bind(harness)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
    let started = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    (conversation, started)
}

async fn live_claimed_command(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    model: &str,
) -> (Uuid, Uuid, Uuid) {
    let (conversation, execution) = live_conversation(pool, owner, machine, harness, model).await;
    let _input = submit_for(pool, owner, conversation).await;
    let outcome = dispatch_next(pool, conversation, gate(), Uuid::now_v7())
        .await
        .unwrap();
    let DispatchOutcome::Dispatched { command_id, .. } = outcome else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let claim = outbox::claim_for_send(pool, &command_row(pool, command_id).await)
        .await
        .unwrap()
        .expect("first claim");
    assert!(claim.newly_claimed);
    (conversation, execution.execution_id, command_id)
}

fn execution_ref(execution: Uuid, conversation: Uuid, machine: Uuid) -> ExecutionRef {
    ExecutionRef {
        execution_id: execution,
        conversation_id: conversation,
        machine_id: machine,
    }
}

async fn start_run(
    pool: &PgPool,
    command: Uuid,
    execution: Uuid,
    conversation: Uuid,
    machine: Uuid,
    at: DateTime<Utc>,
) -> TestResult {
    let mut tx = pool.begin().await?;
    runs::start_in_tx(
        &mut tx,
        command,
        &execution_ref(execution, conversation, machine),
        at,
        at,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn finish_run(
    pool: &PgPool,
    command: Uuid,
    run: ExecutionRef,
    at: DateTime<Utc>,
    duration_ms: u64,
    model: &str,
) -> TestResult {
    let fact = RunFinished {
        execution_id: run.execution_id.to_string(),
        input_command_id: command.to_string(),
        duration_ms,
        usage: vec![ModelUsage {
            model: model.into(),
            agent: "main".into(),
            input_tokens: 10,
            output_tokens: 20,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut tx = pool.begin().await?;
    runs::finish_in_tx(
        &mut tx,
        &fact,
        &run,
        at,
        at,
        &canterlot_hub::pricing::PriceBook::default(),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn run_samples(
    pool: &PgPool,
    command: Uuid,
) -> Result<(Option<i32>, Option<i32>, bool, bool), sqlx::Error> {
    sqlx::query_as(
        "select weekly_before_permille,weekly_after_permille,overlapped,exact
           from runs where input_command_id=$1",
    )
    .bind(command)
    .fetch_one(pool)
    .await
}

async fn set_weekly_reading(
    pool: &PgPool,
    provider: &str,
    account: &str,
    used: i32,
    reset: DateTime<Utc>,
    at: DateTime<Utc>,
) {
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
             weekly_observed_at,updated_at)
         values($1,$2,$3,$4,$5,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=excluded.weekly_used_permille,
           weekly_resets_at=excluded.weekly_resets_at,
           weekly_observed_at=excluded.weekly_observed_at,
           updated_at=clock_timestamp()",
    )
    .bind(provider)
    .bind(account)
    .bind(used)
    .bind(reset)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

async fn observe(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    provider: &str,
    account: &str,
    window: Window,
    used: u16,
) {
    let at = now() - Duration::minutes(1);
    let mut tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: provider.into(),
            account: account.into(),
            window,
            used_permille: used,
            resets_at: Some(at + Duration::hours(3)),
            observed_at: at,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        now(),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

fn query<'a>(
    owner: Uuid,
    machine: Uuid,
    harness: &'a str,
    model: &'a str,
) -> canterlot_hub::quota_identity::ResolveQuery<'a> {
    canterlot_hub::quota_identity::ResolveQuery {
        owner_id: owner,
        machine_id: machine,
        harness,
        model,
        evidence: ModelEvidence::Confirmed,
    }
}

async fn roundtrip_snapshot(
    pool: &PgPool,
    owner: Uuid,
) -> canterlot_hub::quota_identity::QuotaSnapshot {
    snapshot(pool, owner).await.unwrap()
}

fn pair(subscription: &str, account: &str) -> QuotaPair {
    QuotaPair::new(subscription, account).unwrap()
}

// Старая held-команда без назначения: проверяет консервативное чтение истории.
async fn create_legacy_held_command(
    pool: &PgPool,
    machine: Uuid,
    conversation: Uuid,
) -> (Uuid, Uuid, i64) {
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id, conversation_id, generation, state)
         values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id, machine_id, conversation_id, execution_id, execution_generation,
                              kind, payload, delivery_state)
         values($1,$2,$3,$4,1,'deliver_input','{}'::jsonb,'held')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .execute(pool)
    .await
    .unwrap();
    (command, execution, 1)
}

async fn create_wake_job(
    pool: &PgPool,
    owner: Uuid,
    conversation: Uuid,
    run_at: DateTime<Utc>,
) -> Uuid {
    let job = Uuid::now_v7();
    sqlx::query(
        "insert into scheduled_jobs(id, kind, owner_id, conversation_id, run_at, payload)
         values($1,'wake',$2,$3,$4,'{}'::jsonb)",
    )
    .bind(job)
    .bind(owner)
    .bind(conversation)
    .bind(run_at)
    .execute(pool)
    .await
    .unwrap();
    job
}

#[derive(Clone)]
struct RealDispatch {
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution: Uuid,
    generation: i64,
    command: Uuid,
    attempt: i32,
}

async fn real_dispatch(
    pool: &PgPool,
    dispatch: bool,
) -> Result<RealDispatch, Box<dyn std::error::Error + Send + Sync>> {
    let seed = testkit::seed(pool).await;
    testkit::seed_catalog(pool, seed.machine_id).await;
    sqlx::query("update conversations set model='synthetic-small' where id=$1")
        .bind(seed.conversation_id)
        .execute(pool)
        .await?;
    let started = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let submitted = delivery::submit_input(
        pool,
        SubmitInput {
            owner_id: seed.owner_id,
            conversation_id: seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "input".into(),
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    if !dispatch {
        return Ok(RealDispatch {
            owner: seed.owner_id,
            machine: seed.machine_id,
            conversation: seed.conversation_id,
            execution: started.execution_id,
            generation: started.generation as i64,
            command: submitted.command_id,
            attempt: 0,
        });
    }
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    };
    let outcome = dispatch_next(pool, seed.conversation_id, gate, Uuid::now_v7())
        .await
        .unwrap();
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        execution_id,
        generation,
        ..
    } = outcome
    else {
        panic!("expected real dispatch, got {outcome:?}");
    };
    Ok(RealDispatch {
        owner: seed.owner_id,
        machine: seed.machine_id,
        conversation: seed.conversation_id,
        execution: execution_id,
        generation,
        command: command_id,
        attempt,
    })
}

async fn assignment_for_dispatch(
    pool: &PgPool,
    dispatch: &RealDispatch,
    attempt: i32,
    sent_model: &str,
    episode_id: Option<Uuid>,
) -> Result<DispatchAssignment, Box<dyn std::error::Error + Send + Sync>> {
    let snap = snapshot(pool, dispatch.owner).await?;
    let resolved = resolve_on(
        &snap,
        dispatch.owner,
        dispatch.machine,
        "synthetic",
        sent_model,
    );
    let QuotaIdentity::Subscription {
        pair: effective,
        identity,
        ..
    } = resolved
    else {
        panic!("expected resolved subscription, got {resolved:?}");
    };
    Ok(DispatchAssignment {
        owner_id: dispatch.owner,
        command_id: dispatch.command,
        dispatch_attempt: attempt,
        conversation_id: dispatch.conversation,
        machine_id: dispatch.machine,
        execution_id: dispatch.execution,
        execution_generation: dispatch.generation,
        harness: "synthetic".into(),
        group: ProviderGroup::Native,
        physical_account: identity.physical_account.clone(),
        sent_model: sent_model.into(),
        model_evidence: ModelEvidence::Confirmed,
        target: BindingTarget::Pair(effective),
        binding: identity,
        config_generation: snap.config_generation,
        episode_id,
    })
}

/// Запись под настоящей транзакцией и замком очереди: тест не изображает
/// захват на автокоммите. Ошибка откатывает транзакцию, успех фиксирует.
async fn try_record_under_lock(
    pool: &PgPool,
    conversation: Uuid,
    assignment: &DispatchAssignment,
) -> Result<AssignmentRecord, QuotaStoreError> {
    let mut tx = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(conversation)
        .execute(&mut *tx)
        .await?;
    let result = record_dispatch_assignment_in_tx(&mut tx, assignment).await;
    if result.is_ok() {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    result
}

async fn snapshot_resolves_actual_catalog_and_two_labels(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let pi_machine = new_machine(&pool, owner, "pi-machine").await;
    let work_codex = new_machine(&pool, owner, "codex-work").await;
    let owner_codex = new_machine(&pool, owner, "codex-owner").await;
    report(
        &pool,
        owner,
        pi_machine,
        vec![harness(
            "pi",
            "pi",
            "work",
            &[
                "kimi-coding/k3",
                "openai-codex/gpt-6.1",
                "opencode-go/deepseek",
                "openai/gpt-6.1",
            ],
        )],
    )
    .await;
    report(
        &pool,
        owner,
        work_codex,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    report(
        &pool,
        owner,
        owner_codex,
        vec![harness("codex", "codex", "owner", &["gpt-6.1"])],
    )
    .await;
    observe(
        &pool,
        owner,
        work_codex,
        "codex",
        "work",
        Window::Weekly,
        701,
    )
    .await;
    observe(
        &pool,
        owner,
        owner_codex,
        "codex",
        "owner",
        Window::Weekly,
        102,
    )
    .await;
    observe(
        &pool,
        owner,
        pi_machine,
        "kimi",
        "work",
        Window::FiveHour,
        25,
    )
    .await;

    let snap = snapshot(&pool, owner).await?;
    let work = pair("codex", "work");
    let owner_pair = pair("codex", "owner");
    let kimi = pair("kimi", "work");
    assert!(snap.sources.contains_key(&work));
    assert!(snap.sources.contains_key(&owner_pair));
    assert!(snap.sources.contains_key(&kimi));
    assert!(!snap.sources.keys().any(|p| p.subscription == "pi"));
    assert_eq!(snap.readings.get(&work), Some(&ReadingState::Observed));
    assert_eq!(
        snap.readings.get(&owner_pair),
        Some(&ReadingState::Observed)
    );

    let openai_codex = resolve_on(&snap, owner, pi_machine, "pi", "openai-codex/gpt-6.1");
    let QuotaIdentity::Subscription {
        pair: resolved,
        readings,
        origin,
        identity,
        ..
    } = openai_codex
    else {
        panic!("expected codex/work, got {openai_codex:?}");
    };
    assert_eq!(resolved, work);
    assert_eq!(readings, ReadingState::Observed);
    assert_eq!(origin, ResolutionOrigin::Auto);
    assert_eq!(identity.physical_account, "work");
    // Соседний аккаунт owner того же провайдера остаётся отдельной парой и не влияет.
    observe(
        &pool,
        owner,
        owner_codex,
        "codex",
        "owner",
        Window::Weekly,
        102,
    )
    .await;
    let second = roundtrip_snapshot(&pool, owner).await;
    assert_eq!(
        resolve_on(&second, owner, pi_machine, "pi", "openai-codex/gpt-6.1").pair(),
        Some(&work)
    );
    assert_eq!(
        resolve_on(&second, owner, pi_machine, "pi", "kimi-coding/k3").pair(),
        Some(&kimi)
    );
    let opencode = resolve_on(&second, owner, pi_machine, "pi", "opencode-go/deepseek");
    assert!(matches!(
        opencode,
        QuotaIdentity::Subscription {
            pair: ref p,
            readings: ReadingState::Missing,
            ..
        } if p.subscription == "opencode" && p.account == "work"
    ));
    assert!(resolve_on(&second, owner, pi_machine, "pi", "openai/gpt-6.1").is_outside());
    Ok(())
}

fn resolve_on(
    snapshot: &canterlot_hub::quota_identity::QuotaSnapshot,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    model: &str,
) -> QuotaIdentity {
    canterlot_hub::quota_identity::resolve(snapshot, &query(owner, machine, harness, model))
}

async fn remote_pi_and_local_conflict(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let remote_codex = new_machine(&pool, owner, "remote-codex").await;
    let pi_only = new_machine(&pool, owner, "pi-only").await;
    report(
        &pool,
        owner,
        remote_codex,
        vec![harness("codex", "codex", "owner", &["gpt-6.1"])],
    )
    .await;
    report(
        &pool,
        owner,
        pi_only,
        vec![harness(
            "pi",
            "pi",
            "owner",
            &["openai-codex/gpt-6.1", "kimi-coding/k3"],
        )],
    )
    .await;
    observe(
        &pool,
        owner,
        remote_codex,
        "codex",
        "owner",
        Window::FiveHour,
        400,
    )
    .await;
    let snap = snapshot(&pool, owner).await?;
    // Та же метка на другой машине владельца присоединяется к показанию.
    let resolved = resolve_on(&snap, owner, pi_only, "pi", "openai-codex/gpt-6.1");
    assert!(matches!(
        resolved,
        QuotaIdentity::Subscription {
            readings: ReadingState::Observed,
            ..
        }
    ));
    // Без локального совпадения единственная чужая метка не подбирается.
    let other_owner = new_owner(&pool).await;
    let other_pi = new_machine(&pool, other_owner, "pi-other").await;
    let remote_work = new_machine(&pool, other_owner, "codex-work").await;
    report(
        &pool,
        other_owner,
        other_pi,
        vec![harness("pi", "pi", "owner", &["openai-codex/gpt-6.1"])],
    )
    .await;
    report(
        &pool,
        other_owner,
        remote_work,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    let other_snap = snapshot(&pool, other_owner).await?;
    let missing = resolve_on(
        &other_snap,
        other_owner,
        other_pi,
        "pi",
        "openai-codex/gpt-6.1",
    );
    assert!(matches!(
        missing,
        QuotaIdentity::Subscription {
            pair: ref p,
            readings: ReadingState::Missing,
            ..
        } if p == &pair("codex", "owner")
    ));

    // Локальный источник с явно другой меткой требует явной привязки даже при удалённом совпадении.
    let pi_mixed = new_machine(&pool, owner, "pi-mixed").await;
    report(
        &pool,
        owner,
        pi_mixed,
        vec![
            harness("pi", "pi", "owner", &["openai-codex/gpt-6.1"]),
            harness("codex", "codex", "work", &["gpt-6.1"]),
        ],
    )
    .await;
    let mixed = snapshot(&pool, owner).await?;
    let conflict = resolve_on(&mixed, owner, pi_mixed, "pi", "openai-codex/gpt-6.1");
    assert!(matches!(
        conflict,
        QuotaIdentity::Conflict {
            reason: ConflictReason::LocalSourceLabelMismatch { .. },
            ..
        }
    ));
    // Явная привязка к удалённому codex/owner или локальному codex/work возможна по решению владельца.
    let key = BindingKey::new(pi_mixed, "pi", ProviderGroup::Prefix("openai-codex".into()))?;
    let target = BindingTarget::Pair(pair("codex", "owner"));
    let change = set_override_in_tx(&mut *pool.acquire().await?, owner, &key, &target, 0).await?;
    assert_eq!(change.revision, 1);
    let after = roundtrip_snapshot(&pool, owner).await;
    let manual = resolve_on(&after, owner, pi_mixed, "pi", "openai-codex/gpt-6.1");
    assert!(matches!(
        manual,
        QuotaIdentity::Subscription {
            pair: ref p,
            origin: ResolutionOrigin::Manual { revision: 1 },
            ..
        } if p == &pair("codex", "owner")
    ));
    Ok(())
}

async fn reset_recreate_no_observation_and_stale_revision(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let pi_machine = new_machine(&pool, owner, "pi").await;
    let codex_machine = new_machine(&pool, owner, "codex").await;
    let pi_harnesses = vec![harness(
        "pi",
        "pi",
        "owner",
        &["openai-codex/gpt-6.1", "kimi-coding/k3", "openai/gpt-6.1"],
    )];
    report(&pool, owner, pi_machine, pi_harnesses.clone()).await;
    report(
        &pool,
        owner,
        codex_machine,
        vec![harness("codex", "codex", "owner", &["gpt-6.1"])],
    )
    .await;
    let snap = snapshot(&pool, owner).await?;
    let no_reading = resolve_on(&snap, owner, pi_machine, "pi", "openai-codex/gpt-6.1");
    assert!(matches!(
        no_reading,
        QuotaIdentity::Subscription {
            readings: ReadingState::Missing,
            ..
        }
    ));
    let key = BindingKey::new(
        pi_machine,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let outside = BindingTarget::Outside;
    let first = set_override_in_tx(&mut *pool.acquire().await?, owner, &key, &outside, 0).await?;
    assert_eq!(first.revision, 1);
    assert_eq!(first.generation, 1);
    assert!(matches!(
        resolve_on(
            &roundtrip_snapshot(&pool, owner).await,
            owner,
            pi_machine,
            "pi",
            "openai-codex/gpt-6.1"
        ),
        QuotaIdentity::Outside {
            origin: ResolutionOrigin::Manual { revision: 1 },
            ..
        }
    ));
    // Исчезновение и повторное появление строки каталога не стирает правило.
    sqlx::query("delete from machine_harnesses where machine_id=$1")
        .bind(pi_machine)
        .execute(&pool)
        .await?;
    let gone = snapshot(&pool, owner).await?;
    assert!(gone.overrides.contains_key(&key));
    assert_eq!(
        binding_views(&gone)[0].availability,
        BindingAvailability::OrphanedKey
    );
    report(&pool, owner, pi_machine, pi_harnesses).await;
    let recreated = snapshot(&pool, owner).await?;
    assert!(recreated.overrides.contains_key(&key));
    assert_eq!(
        binding_views(&recreated)[0].availability,
        BindingAvailability::Available
    );
    // Устаревшая ревизия не перезаписывает и не сбрасывает.
    let stale_set = set_override_in_tx(
        &mut *pool.acquire().await?,
        owner,
        &key,
        &BindingTarget::Pair(pair("codex", "owner")),
        0,
    )
    .await;
    assert!(matches!(
        stale_set,
        Err(QuotaStoreError::StaleRevision { current: 1 })
    ));
    let reset = reset_override_in_tx(&mut *pool.acquire().await?, owner, &key, 1).await?;
    assert_eq!(reset.revision, 2);
    assert_eq!(reset.generation, 2);
    assert!(reset.current.is_none());
    assert!(matches!(
        reset_override_in_tx(&mut *pool.acquire().await?, owner, &key, 1).await,
        Err(QuotaStoreError::StaleRevision { current: 2 })
    ));
    // После сброса правило можно создать заново, ревизия растёт монотонно.
    let target = BindingTarget::Pair(pair("codex", "owner"));
    let again = set_override_in_tx(&mut *pool.acquire().await?, owner, &key, &target, 2).await?;
    assert_eq!(again.revision, 3);
    assert_eq!(again.generation, 3);
    assert!(matches!(
        resolve_on(
            &roundtrip_snapshot(&pool, owner).await,
            owner,
            pi_machine,
            "pi",
            "openai-codex/gpt-6.1"
        ),
        QuotaIdentity::Subscription {
            pair: ref p,
            origin: ResolutionOrigin::Manual { revision: 3 },
            ..
        } if p == &pair("codex", "owner")
    ));
    Ok(())
}

async fn manual_conflict_and_validation(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let pi_machine = new_machine(&pool, owner, "pi").await;
    let codex_machine = new_machine(&pool, owner, "codex").await;
    report(
        &pool,
        owner,
        pi_machine,
        vec![harness(
            "pi",
            "pi",
            "owner",
            &["openai-codex/gpt-6.1", "kimi-coding/k3"],
        )],
    )
    .await;
    report(
        &pool,
        owner,
        codex_machine,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    let key = BindingKey::new(
        pi_machine,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let target = BindingTarget::Pair(pair("codex", "work"));
    let change = set_override_in_tx(&mut *pool.acquire().await?, owner, &key, &target, 0).await?;
    assert_eq!(change.revision, 1);
    // Цель исчезла из предложений владельца: конфликт, не авто.
    report(&pool, owner, codex_machine, vec![]).await;
    let snap = snapshot(&pool, owner).await?;
    let conflict = resolve_on(&snap, owner, pi_machine, "pi", "openai-codex/gpt-6.1");
    assert!(matches!(
        conflict,
        QuotaIdentity::Conflict {
            reason: ConflictReason::ManualTargetUnavailable { .. },
            ..
        }
    ));
    assert_eq!(
        binding_views(&snap)[0].availability,
        BindingAvailability::OrphanedTarget
    );
    // Сброс осиротевшей цели разрешён.
    let reset = reset_override_in_tx(&mut *pool.acquire().await?, owner, &key, 1).await?;
    assert_eq!(reset.revision, 2);

    // Чужая машина/цель и отвязка нативного источника отклоняются строго.
    let other_owner = new_owner(&pool).await;
    let other_machine = new_machine(&pool, other_owner, "other").await;
    report(
        &pool,
        other_owner,
        other_machine,
        vec![harness("codex", "codex", "other", &["gpt-6.1"])],
    )
    .await;
    let foreign_key = BindingKey::new(other_machine, "codex", ProviderGroup::Native)?;
    let foreign_set = set_override_in_tx(
        &mut *pool.acquire().await?,
        owner,
        &foreign_key,
        &BindingTarget::Outside,
        2,
    )
    .await;
    assert!(matches!(
        foreign_set,
        Err(QuotaStoreError::InvalidBinding(
            canterlot_hub::quota_identity::BindingValidationError::ForeignMachine
        ))
    ));
    report(
        &pool,
        owner,
        codex_machine,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    let codex_key = BindingKey::new(codex_machine, "codex", ProviderGroup::Native)?;
    let codex_snap = snapshot(&pool, owner).await?;
    assert!(matches!(
        validate_target(&codex_snap, &codex_key, &BindingTarget::Outside),
        Err(canterlot_hub::quota_identity::BindingValidationError::NativeDetachment)
    ));
    let kimi_key = BindingKey::new(
        pi_machine,
        "pi",
        ProviderGroup::Prefix("kimi-coding".into()),
    )?;
    let kimi = snapshot(&pool, owner).await?;
    assert!(matches!(
        validate_target(&kimi, &kimi_key, &BindingTarget::Outside),
        Err(canterlot_hub::quota_identity::BindingValidationError::NativeDetachment)
    ));
    let pair_key = BindingKey::new(
        pi_machine,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let cross_target = BindingTarget::Pair(pair("codex", "other"));
    let cross = set_override_in_tx(
        &mut *pool.acquire().await?,
        owner,
        &pair_key,
        &cross_target,
        2,
    )
    .await;
    assert!(matches!(
        cross,
        Err(QuotaStoreError::InvalidBinding(
            canterlot_hub::quota_identity::BindingValidationError::TargetNotOffered
        ))
    ));
    Ok(())
}

async fn conservative_old_data(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "old").await;
    let conversation = new_conversation(&pool, owner, machine).await;
    // Старая база: нет строк quota_owner_state/generations/overrides, нет каталога.
    let snap = snapshot(&pool, owner).await?;
    assert_eq!(snap.binding_revision, 0);
    assert_eq!(snap.config_generation, 0);
    assert!(snap.overrides.is_empty());
    assert!(snap.generations.is_empty());
    let legacy_native = resolve_on(&snap, owner, machine, "claude_code", "opus");
    assert!(matches!(
        legacy_native,
        QuotaIdentity::Subscription {
            pair: ref p,
            readings: ReadingState::Missing,
            ..
        } if p == &pair("claude", "owner")
    ));
    let legacy_pi = resolve_on(&snap, owner, machine, "pi", "legacy-model");
    assert!(matches!(
        legacy_pi,
        QuotaIdentity::LegacyUnknown {
            reason: LegacyReason::LegacyModelId,
            ..
        }
    ));
    let mut pending = query(owner, machine, "pi", "kimi-coding/k3");
    pending.evidence = ModelEvidence::PendingUnlisted;
    assert!(matches!(
        canterlot_hub::quota_identity::resolve(&snap, &pending),
        QuotaIdentity::LegacyUnknown {
            reason: LegacyReason::UnconfirmedModel,
            ..
        }
    ));
    // Старая команда без назначения не угадывается; старее задание пробуждения без строки — Missing.
    let (command, _, _) = create_legacy_held_command(&pool, machine, conversation).await;
    let mut conn = pool.acquire().await?;
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, command).await?,
        CommandAssignment::Missing
    );
    assert_eq!(
        dispatch_assignment_for_attempt_in_tx(&mut conn, command, 1).await?,
        None
    );
    let job = create_wake_job(&pool, owner, conversation, now() + Duration::hours(1)).await;
    let binding = BindingIdentity {
        owner_id: owner,
        machine_id: machine,
        harness: "claude_code".into(),
        group: ProviderGroup::Native,
        physical_account: "owner".into(),
        generation: 0,
        override_revision: None,
    };
    assert_eq!(
        validate_wake_recheck_in_tx(&mut conn, owner, job, &binding).await?,
        WakeCheck::Missing
    );
    Ok(())
}

async fn immutable_assignment_retry_replay_and_missing_attempt(pool: PgPool) -> TestResult {
    // Held-команда без первого захвата не получает новую печать.
    let held = real_dispatch(&pool, false).await?;
    let held_assignment = assignment_for_dispatch(&pool, &held, 1, "synthetic-small", None).await?;
    assert!(matches!(
        try_record_under_lock(&pool, held.conversation, &held_assignment).await,
        Err(QuotaStoreError::NotFirstClaim(_))
    ));
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut *pool.acquire().await?, held.command).await?,
        CommandAssignment::Missing
    );

    // Настоящий submit + dispatch: pending-команда с реальной попыткой 1.
    let dispatch = real_dispatch(&pool, true).await?;
    assert_eq!(dispatch.attempt, 1);
    let base = assignment_for_dispatch(&pool, &dispatch, 1, "synthetic-small", None).await?;

    let mut wrong_attempt = base.clone();
    wrong_attempt.dispatch_attempt = 2;
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &wrong_attempt).await,
        Err(QuotaStoreError::NotFirstClaim(_))
    ));
    let mut wrong_label = base.clone();
    wrong_label.physical_account = "other".into();
    wrong_label.binding.physical_account = "other".into();
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &wrong_label).await,
        Err(QuotaStoreError::Invalid(_))
    ));
    let mut wrong_target = base.clone();
    wrong_target.target = BindingTarget::Pair(pair("codex", "owner"));
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &wrong_target).await,
        Err(QuotaStoreError::Invalid(_))
    ));
    let mut wrong_group = base.clone();
    let invalid_group = ProviderGroup::Prefix("openai-codex".into());
    wrong_group.group = invalid_group.clone();
    wrong_group.binding.group = invalid_group;
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &wrong_group).await,
        Err(QuotaStoreError::InvalidBinding(_))
    ));

    let t0 = now();
    let other_episode = {
        let mut tx = pool.begin().await?;
        let episode = ensure_active_episode_in_tx(
            &mut tx,
            dispatch.owner,
            &pair("claude", "other"),
            EpisodeKind::Quota,
            Window::Weekly,
            Some(t0 + Duration::days(3)),
            t0,
        )
        .await?;
        tx.commit().await?;
        episode
    };
    let mut wrong_episode = base.clone();
    wrong_episode.episode_id = Some(other_episode.id);
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &wrong_episode).await,
        Err(QuotaStoreError::Invalid(_))
    ));
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut *pool.acquire().await?, dispatch.command)
            .await?,
        CommandAssignment::Missing,
        "no stale stamp after rejected new claims"
    );

    let target_pair = base.target.pair().unwrap().clone();
    let episode = {
        let mut tx = pool.begin().await?;
        let episode = ensure_active_episode_in_tx(
            &mut tx,
            dispatch.owner,
            &target_pair,
            EpisodeKind::Quota,
            Window::Weekly,
            Some(t0 + Duration::days(3)),
            t0,
        )
        .await?;
        tx.commit().await?;
        episode
    };
    let mut first = base.clone();
    first.episode_id = Some(episode.id);
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &first).await?,
        AssignmentRecord::Created(_)
    ));
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &first).await?,
        AssignmentRecord::Replayed(_)
    ));

    // Истёкший эпизод и новое поколение правил не мешают точному replay
    // исторического назначения и не переписывают строку.
    {
        let mut tx = pool.begin().await?;
        sqlx::query("update quota_episodes set resets_at=$2 where id=$1")
            .bind(episode.id)
            .bind(t0 - Duration::hours(1))
            .execute(&mut *tx)
            .await?;
        bump_config_generation_in_tx(&mut tx, dispatch.owner).await?;
        tx.commit().await?;
    }
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &first).await?,
        AssignmentRecord::Replayed(_)
    ));
    let mut changed = first.clone();
    changed.sent_model = "synthetic-large".into();
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &changed).await,
        Err(QuotaStoreError::AssignmentConflict)
    ));
    // Неизменяемость держит и сама база, в настоящей транзакции.
    {
        let mut tx = pool.begin().await?;
        let update = sqlx::query(
            "update quota_dispatch_assignments set sent_model='changed' where command_id=$1",
        )
        .bind(dispatch.command)
        .execute(&mut *tx)
        .await;
        assert!(update.is_err());
        tx.rollback().await?;
    }

    // Легальная отложенная/отозванная до передачи попытка и повторная выдача
    // с новой попыткой: вторая печать разрешена, история первой не переписана.
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    };
    let receipt = receipts::apply_input_receipt(
        &pool,
        dispatch.command,
        1,
        InputReceipt::Withdrawn,
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(receipt, ApplyOutcome::Applied { .. }));
    let outcome = dispatch_next(&pool, dispatch.conversation, gate, Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        execution_id,
        generation,
        ..
    } = outcome
    else {
        panic!("expected redispatch, got {outcome:?}");
    };
    assert_eq!(command_id, dispatch.command);
    assert_eq!(attempt, 2);
    assert_eq!(execution_id, dispatch.execution);
    assert_eq!(generation, dispatch.generation);
    let second = assignment_for_dispatch(&pool, &dispatch, 2, "synthetic-small", None).await?;
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &second).await?,
        AssignmentRecord::Created(_)
    ));
    let mut conn = pool.acquire().await?;
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, dispatch.command).await?,
        CommandAssignment::Ambiguous
    );
    assert_eq!(
        dispatch_assignment_for_attempt_in_tx(&mut conn, dispatch.command, 1).await?,
        Some(first.clone())
    );
    assert_eq!(
        dispatch_assignment_for_attempt_in_tx(&mut conn, dispatch.command, 2).await?,
        Some(second)
    );
    assert_eq!(
        dispatch_assignment_for_attempt_in_tx(&mut conn, dispatch.command, 3).await?,
        None
    );
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, Uuid::now_v7()).await?,
        CommandAssignment::Missing
    );
    drop(conn);
    // Старое назначение после смены попытки и правил всё ещё читается как replay.
    assert!(matches!(
        try_record_under_lock(&pool, dispatch.conversation, &first).await?,
        AssignmentRecord::Replayed(_)
    ));
    Ok(())
}

async fn stale_grants_and_episode_rollover(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "machine").await;
    let conversation = new_conversation(&pool, owner, machine).await;
    report(
        &pool,
        owner,
        machine,
        vec![harness("codex", "codex", "owner", &["gpt-6.1"])],
    )
    .await;
    let t0 = now();
    let t1 = t0 + Duration::days(3);
    let t2 = t0 + Duration::days(5);
    let t3 = t0 + Duration::days(8);
    let quota_pair = pair("codex", "owner");
    let key = BindingKey::new(machine, "codex", ProviderGroup::Native)?;
    let binding = resolve_on(
        &snapshot(&pool, owner).await?,
        owner,
        machine,
        "codex",
        "gpt-6.1",
    )
    .binding_identity()
    .unwrap()
    .clone();

    let mut conn = pool.acquire().await?;
    let e1 = ensure_active_episode_in_tx(
        &mut conn,
        owner,
        &quota_pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(t1),
        t0,
    )
    .await?;
    let same = ensure_active_episode_in_tx(
        &mut conn,
        owner,
        &quota_pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(t1),
        t0,
    )
    .await?;
    assert_eq!(same.id, e1.id);
    let grant = grant_reserve_in_tx(
        &mut conn,
        owner,
        &ReserveGrantRequest {
            conversation_id: conversation,
            pair: &quota_pair,
            episode_id: e1.id,
            binding: &binding,
            expires_at: Some(t1),
            now: t0,
        },
    )
    .await?;
    assert_eq!(
        validate_reserve_grant_in_tx(&mut conn, owner, conversation, &quota_pair, &binding, t0)
            .await?,
        GrantValidation::Active(grant.clone())
    );
    // Истёкший срок — устаревшее разрешение, а не действующее.
    assert!(matches!(
        validate_reserve_grant_in_tx(
            &mut conn,
            owner,
            conversation,
            &quota_pair,
            &binding,
            t1 + Duration::seconds(1)
        )
        .await?,
        GrantValidation::Stale {
            reason: "expired",
            ..
        }
    ));
    // Смена окна закрывает эпизод и открывает новый id; старое разрешение устаревает.
    let e2 = ensure_active_episode_in_tx(
        &mut conn,
        owner,
        &quota_pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(t2),
        t0 + Duration::minutes(1),
    )
    .await?;
    assert_ne!(e2.id, e1.id);
    assert!(matches!(
        validate_reserve_grant_in_tx(&mut conn, owner, conversation, &quota_pair, &binding, t0)
            .await?,
        GrantValidation::Stale {
            reason: "episode",
            ..
        }
    ));
    let grant2 = grant_reserve_in_tx(
        &mut conn,
        owner,
        &ReserveGrantRequest {
            conversation_id: conversation,
            pair: &quota_pair,
            episode_id: e2.id,
            binding: &binding,
            expires_at: Some(t2),
            now: t0 + Duration::minutes(1),
        },
    )
    .await?;
    // Смена привязки/каталога: A→B→A поднимает поколение дважды и старое не воскресает.
    let g1 = bump_binding_generation_in_tx(&mut conn, owner, &key).await?;
    assert_eq!(g1, 1);
    let binding1 = resolve_on(
        &snapshot(&pool, owner).await?,
        owner,
        machine,
        "codex",
        "gpt-6.1",
    )
    .binding_identity()
    .unwrap()
    .clone();
    assert_eq!(binding1.generation, 1);
    assert!(matches!(
        validate_reserve_grant_in_tx(&mut conn, owner, conversation, &quota_pair, &binding1, t0)
            .await?,
        GrantValidation::Stale {
            reason: "binding",
            ..
        }
    ));
    let grant3 = grant_reserve_in_tx(
        &mut conn,
        owner,
        &ReserveGrantRequest {
            conversation_id: conversation,
            pair: &quota_pair,
            episode_id: e2.id,
            binding: &binding1,
            expires_at: Some(t2),
            now: t0 + Duration::minutes(2),
        },
    )
    .await?;
    let g2 = bump_binding_generation_in_tx(&mut conn, owner, &key).await?;
    assert_eq!(g2, 2);
    assert!(matches!(
        validate_reserve_grant_in_tx(&mut conn, owner, conversation, &quota_pair, &binding1, t0)
            .await?,
        GrantValidation::Stale {
            reason: "binding",
            ..
        }
    ));
    let binding2 = resolve_on(
        &snapshot(&pool, owner).await?,
        owner,
        machine,
        "codex",
        "gpt-6.1",
    )
    .binding_identity()
    .unwrap()
    .clone();
    assert_eq!(binding2.generation, 2);
    let grant4 = grant_reserve_in_tx(
        &mut conn,
        owner,
        &ReserveGrantRequest {
            conversation_id: conversation,
            pair: &quota_pair,
            episode_id: e2.id,
            binding: &binding2,
            expires_at: Some(t2),
            now: t0 + Duration::minutes(3),
        },
    )
    .await?;
    // Смена правил владельца инвалидирует разрешение даже при прежнем сроке и паре.
    let config1 = bump_config_generation_in_tx(&mut conn, owner).await?;
    assert_eq!(config1, 1);
    assert!(matches!(
        validate_reserve_grant_in_tx(&mut conn, owner, conversation, &quota_pair, &binding2, t0)
            .await?,
        GrantValidation::Stale {
            reason: "config",
            ..
        }
    ));
    let e3 = ensure_active_episode_in_tx(
        &mut conn,
        owner,
        &quota_pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(t2),
        t0 + Duration::minutes(4),
    )
    .await?;
    assert_ne!(e3.id, e2.id);
    let grant5 = grant_reserve_in_tx(
        &mut conn,
        owner,
        &ReserveGrantRequest {
            conversation_id: conversation,
            pair: &quota_pair,
            episode_id: e3.id,
            binding: &binding2,
            expires_at: Some(t2),
            now: t0 + Duration::minutes(4),
        },
    )
    .await?;
    assert_eq!(
        validate_reserve_grant_in_tx(&mut conn, owner, conversation, &quota_pair, &binding2, t0)
            .await?,
        GrantValidation::Active(grant5)
    );
    let _ = (grant2, grant3, grant4);

    // Проверки пробуждения привязаны к тому же эпизоду, привязке и поколению.
    let job1 = create_wake_job(&pool, owner, conversation, t0 + Duration::hours(1)).await;
    let request = WakeRecheckRequest {
        job_id: job1,
        conversation_id: conversation,
        pair: &quota_pair,
        episode_kind: EpisodeKind::WeeklyReserve,
        window: Window::Weekly,
        episode_id: e3.id,
        binding: &binding2,
        now: t0 + Duration::minutes(5),
    };
    assert!(matches!(
        record_wake_recheck_in_tx(&mut conn, owner, &request).await?,
        WakeRecheckRecord::Created(_)
    ));
    assert!(matches!(
        record_wake_recheck_in_tx(&mut conn, owner, &request).await?,
        WakeRecheckRecord::Replayed(_)
    ));
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut conn, owner, job1, &binding2).await?,
        WakeCheck::Current(_)
    ));
    // A→B→A для пробуждения.
    let g3 = bump_binding_generation_in_tx(&mut conn, owner, &key).await?;
    assert_eq!(g3, 3);
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut conn, owner, job1, &binding2).await?,
        WakeCheck::Stale {
            reason: "binding",
            ..
        }
    ));
    let binding3 = resolve_on(
        &snapshot(&pool, owner).await?,
        owner,
        machine,
        "codex",
        "gpt-6.1",
    )
    .binding_identity()
    .unwrap()
    .clone();
    let job2 = create_wake_job(&pool, owner, conversation, t0 + Duration::hours(2)).await;
    record_wake_recheck_in_tx(
        &mut conn,
        owner,
        &WakeRecheckRequest {
            job_id: job2,
            conversation_id: conversation,
            pair: &quota_pair,
            episode_kind: EpisodeKind::WeeklyReserve,
            window: Window::Weekly,
            episode_id: e3.id,
            binding: &binding3,
            now: t0 + Duration::minutes(6),
        },
    )
    .await?;
    assert_eq!(bump_config_generation_in_tx(&mut conn, owner).await?, 2);
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut conn, owner, job2, &binding3).await?,
        WakeCheck::Stale {
            reason: "config",
            ..
        }
    ));
    let e4 = ensure_active_episode_in_tx(
        &mut conn,
        owner,
        &quota_pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(t2),
        t0 + Duration::minutes(7),
    )
    .await?;
    let job3 = create_wake_job(&pool, owner, conversation, t0 + Duration::hours(3)).await;
    record_wake_recheck_in_tx(
        &mut conn,
        owner,
        &WakeRecheckRequest {
            job_id: job3,
            conversation_id: conversation,
            pair: &quota_pair,
            episode_kind: EpisodeKind::WeeklyReserve,
            window: Window::Weekly,
            episode_id: e4.id,
            binding: &binding3,
            now: t0 + Duration::minutes(7),
        },
    )
    .await?;
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut conn, owner, job3, &binding3).await?,
        WakeCheck::Current(_)
    ));
    // Перекат окна закрывает и это пробуждение.
    let e5 = ensure_active_episode_in_tx(
        &mut conn,
        owner,
        &quota_pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(t3),
        t0 + Duration::minutes(8),
    )
    .await?;
    assert_ne!(e5.id, e4.id);
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut conn, owner, job3, &binding3).await?,
        WakeCheck::Stale {
            reason: "episode",
            ..
        }
    ));

    // Kimi не получает вымышленную неделю: недельный эпизод/резерв отклоняется.
    let kimi = pair("kimi", "owner");
    assert!(matches!(
        ensure_active_episode_in_tx(
            &mut conn,
            owner,
            &kimi,
            EpisodeKind::WeeklyReserve,
            Window::Weekly,
            Some(t1),
            t0,
        )
        .await,
        Err(QuotaStoreError::Invalid(_))
    ));
    assert!(matches!(
        ensure_active_episode_in_tx(
            &mut conn,
            owner,
            &kimi,
            EpisodeKind::Quota,
            Window::Weekly,
            Some(t1),
            t0,
        )
        .await,
        Err(QuotaStoreError::Invalid(_))
    ));
    assert!(
        ensure_active_episode_in_tx(
            &mut conn,
            owner,
            &kimi,
            EpisodeKind::Quota,
            Window::FiveHour,
            Some(t1),
            t0,
        )
        .await
        .is_ok()
    );
    Ok(())
}

async fn wake_recheck_survives_reset_until_rollover(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "machine").await;
    let conversation = new_conversation(&pool, owner, machine).await;
    report(
        &pool,
        owner,
        machine,
        vec![harness("codex", "codex", "owner", &["gpt-6.1"])],
    )
    .await;
    let t0 = now();
    let reset = t0 + Duration::hours(2);
    let grace = Duration::minutes(2);
    let bind_at = t0 + Duration::minutes(5);
    let after_grace = reset + grace;
    let retry_at = after_grace + Duration::hours(3);
    let reset2 = reset + Duration::days(3);
    let pair = pair("codex", "owner");
    let binding = resolve_on(
        &snapshot(&pool, owner).await?,
        owner,
        machine,
        "codex",
        "gpt-6.1",
    )
    .binding_identity()
    .unwrap()
    .clone();

    let mut tx = pool.begin().await?;
    let episode = ensure_active_episode_in_tx(
        &mut tx,
        owner,
        &pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(reset),
        t0,
    )
    .await?;
    let job = create_wake_job(&pool, owner, conversation, reset + grace).await;
    let request = WakeRecheckRequest {
        job_id: job,
        conversation_id: conversation,
        pair: &pair,
        episode_kind: EpisodeKind::WeeklyReserve,
        window: Window::Weekly,
        episode_id: episode.id,
        binding: &binding,
        now: bind_at,
    };
    assert!(matches!(
        record_wake_recheck_in_tx(&mut tx, owner, &request).await?,
        WakeRecheckRecord::Created(_)
    ));
    assert!(matches!(
        record_wake_recheck_in_tx(&mut tx, owner, &request).await?,
        WakeRecheckRecord::Replayed(_)
    ));
    let grant = grant_reserve_in_tx(
        &mut tx,
        owner,
        &ReserveGrantRequest {
            conversation_id: conversation,
            pair: &pair,
            episode_id: episode.id,
            binding: &binding,
            // Срок разрешения дальше сброса: устаревание ниже идёт от эпизода, а не от expires_at.
            expires_at: Some(reset + Duration::days(10)),
            now: t0,
        },
    )
    .await?;
    assert_eq!(
        validate_reserve_grant_in_tx(&mut tx, owner, conversation, &pair, &binding, t0).await?,
        GrantValidation::Active(grant)
    );

    // Ровно в срок сброса и после grace эпизод всё ещё текущий для сверки сброса
    // и повторов; ensure с тем же resets_at не создаёт новый эпизод.
    let same_reset = ensure_active_episode_in_tx(
        &mut tx,
        owner,
        &pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(reset),
        reset,
    )
    .await?;
    assert_eq!(same_reset.id, episode.id);
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut tx, owner, job, &binding).await?,
        WakeCheck::Current(_)
    ));
    // Тратить резерв с прошедшим сроком эпизода по-прежнему нельзя.
    assert!(matches!(
        validate_reserve_grant_in_tx(&mut tx, owner, conversation, &pair, &binding, reset).await?,
        GrantValidation::Stale {
            reason: "episode",
            ..
        }
    ));
    assert!(matches!(
        grant_reserve_in_tx(
            &mut tx,
            owner,
            &ReserveGrantRequest {
                conversation_id: conversation,
                pair: &pair,
                episode_id: episode.id,
                binding: &binding,
                expires_at: Some(reset + Duration::days(10)),
                now: reset,
            },
        )
        .await,
        Err(QuotaStoreError::StaleEpisode)
    ));

    let same_after_grace = ensure_active_episode_in_tx(
        &mut tx,
        owner,
        &pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(reset),
        after_grace,
    )
    .await?;
    assert_eq!(same_after_grace.id, episode.id);
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut tx, owner, job, &binding).await?,
        WakeCheck::Current(_)
    ));
    assert!(matches!(
        validate_reserve_grant_in_tx(&mut tx, owner, conversation, &pair, &binding, after_grace)
            .await?,
        GrantValidation::Stale {
            reason: "episode",
            ..
        }
    ));

    // После сброса задание можно перенести/перезаписать на том же эпизоде, и
    // поздний повтор сброса остаётся действующим до нового окна.
    sqlx::query("update scheduled_jobs set run_at=$2 where id=$1")
        .bind(job)
        .bind(retry_at)
        .execute(&mut *tx)
        .await?;
    let same_retry = ensure_active_episode_in_tx(
        &mut tx,
        owner,
        &pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(reset),
        retry_at,
    )
    .await?;
    assert_eq!(same_retry.id, episode.id);
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut tx, owner, job, &binding).await?,
        WakeCheck::Current(_)
    ));
    let retry_job = create_wake_job(&pool, owner, conversation, retry_at).await;
    let retry_request = WakeRecheckRequest {
        job_id: retry_job,
        conversation_id: conversation,
        pair: &pair,
        episode_kind: EpisodeKind::WeeklyReserve,
        window: Window::Weekly,
        episode_id: episode.id,
        binding: &binding,
        now: retry_at,
    };
    assert!(matches!(
        record_wake_recheck_in_tx(&mut tx, owner, &retry_request).await?,
        WakeRecheckRecord::Created(_)
    ));
    assert!(matches!(
        record_wake_recheck_in_tx(&mut tx, owner, &retry_request).await?,
        WakeRecheckRecord::Replayed(_)
    ));
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut tx, owner, retry_job, &binding).await?,
        WakeCheck::Current(_)
    ));
    // Старое verified-задание тоже не обходит проверку эпизода.
    let verified_job = create_wake_job(&pool, owner, conversation, reset + grace).await;
    sqlx::query("update scheduled_jobs set payload='{\"verified\":true}'::jsonb where id=$1")
        .bind(verified_job)
        .execute(&mut *tx)
        .await?;
    assert!(matches!(
        record_wake_recheck_in_tx(
            &mut tx,
            owner,
            &WakeRecheckRequest {
                job_id: verified_job,
                conversation_id: conversation,
                pair: &pair,
                episode_kind: EpisodeKind::WeeklyReserve,
                window: Window::Weekly,
                episode_id: episode.id,
                binding: &binding,
                now: retry_at,
            },
        )
        .await?,
        WakeRecheckRecord::Created(_)
    ));
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut tx, owner, verified_job, &binding).await?,
        WakeCheck::Current(_)
    ));

    // Новое окно (другой resets_at) открывает новый эпизод и закрывает старый.
    let e2 = ensure_active_episode_in_tx(
        &mut tx,
        owner,
        &pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        Some(reset2),
        retry_at + Duration::minutes(1),
    )
    .await?;
    assert_ne!(e2.id, episode.id);
    for stale_job in [job, retry_job, verified_job] {
        assert!(matches!(
            validate_wake_recheck_in_tx(&mut tx, owner, stale_job, &binding).await?,
            WakeCheck::Stale {
                reason: "episode",
                ..
            }
        ));
    }
    // Повтор записи старого задания после переката окна не воскрешает его.
    assert!(matches!(
        record_wake_recheck_in_tx(&mut tx, owner, &retry_request).await,
        Err(QuotaStoreError::StaleEpisode)
    ));
    let new_job = create_wake_job(&pool, owner, conversation, reset2 + grace).await;
    assert!(matches!(
        record_wake_recheck_in_tx(
            &mut tx,
            owner,
            &WakeRecheckRequest {
                job_id: new_job,
                conversation_id: conversation,
                pair: &pair,
                episode_kind: EpisodeKind::WeeklyReserve,
                window: Window::Weekly,
                episode_id: e2.id,
                binding: &binding,
                now: retry_at + Duration::minutes(1),
            },
        )
        .await?,
        WakeRecheckRecord::Created(_)
    ));
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut tx, owner, new_job, &binding).await?,
        WakeCheck::Current(_)
    ));
    tx.commit().await?;
    Ok(())
}

async fn snapshot_reads_are_coherent_and_guarded(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let pi_machine = new_machine(&pool, owner, "pi").await;
    let codex_machine = new_machine(&pool, owner, "codex").await;
    report(
        &pool,
        owner,
        pi_machine,
        vec![harness("pi", "pi", "owner", &["openai-codex/gpt-6.1"])],
    )
    .await;
    report(
        &pool,
        owner,
        codex_machine,
        vec![harness("codex", "codex", "owner", &["gpt-6.1"])],
    )
    .await;
    let key = BindingKey::new(
        pi_machine,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let target = BindingTarget::Pair(pair("codex", "owner"));

    // Отдельное RR-чтение не видит незафиксированную привязку и не смешивает
    // ревизию/поколение: либо всё старое, либо всё новое.
    let mut writer = pool.begin().await?;
    let change = set_override_in_tx(&mut writer, owner, &key, &target, 0).await?;
    assert_eq!(change.revision, 1);
    let old_snapshot = snapshot(&pool, owner).await?;
    assert_eq!(old_snapshot.binding_revision, 0);
    assert!(old_snapshot.overrides.is_empty());
    assert_eq!(old_snapshot.generations.get(&key).copied().unwrap_or(0), 0);
    writer.commit().await?;
    let new_snapshot = snapshot(&pool, owner).await?;
    assert_eq!(new_snapshot.binding_revision, 1);
    assert_eq!(
        new_snapshot.overrides.get(&key).map(|rule| rule.revision),
        Some(1)
    );
    assert_eq!(new_snapshot.generations.get(&key).copied(), Some(1));

    // Сброс и повторная запись той же цели A→B→A: ревизия и поколения растут,
    // старый снимок с той же целью признаётся устаревшим (не по времени).
    {
        let mut tx = pool.begin().await?;
        reset_override_in_tx(&mut tx, owner, &key, 1).await?;
        tx.commit().await?;
    }
    let reset_snapshot = snapshot(&pool, owner).await?;
    assert_eq!(reset_snapshot.binding_revision, 2);
    assert_eq!(reset_snapshot.generations.get(&key).copied(), Some(2));
    {
        let mut tx = pool.begin().await?;
        set_override_in_tx(&mut tx, owner, &key, &target, 2).await?;
        tx.commit().await?;
    }
    let aba_snapshot = snapshot(&pool, owner).await?;
    assert_eq!(aba_snapshot.binding_revision, 3);
    assert_eq!(aba_snapshot.generations.get(&key).copied(), Some(3));
    assert_eq!(
        aba_snapshot
            .overrides
            .get(&key)
            .map(|rule| rule.target.clone()),
        Some(target.clone())
    );

    // Детерминированное чередование в READ COMMITTED без ожиданий: страж до
    // коммита писателя не равен стражу после; старое решение отклоняется.
    let mut reader = pool.begin().await?;
    assert!(!snapshot_still_current_in_tx(&mut reader, &new_snapshot).await?);
    assert!(!snapshot_still_current_in_tx(&mut reader, &reset_snapshot).await?);
    assert!(snapshot_still_current_in_tx(&mut reader, &aba_snapshot).await?);
    let before = guard_in_tx(&mut reader, owner).await?;
    let mut writer = pool.begin().await?;
    bump_config_generation_in_tx(&mut writer, owner).await?;
    writer.commit().await?;
    let after = guard_in_tx(&mut reader, owner).await?;
    assert_ne!(before, after);
    let after_snapshot = load_snapshot_in_tx(&mut reader, owner).await?;
    assert_eq!(after_snapshot.config_generation, after.config_generation);
    assert!(!snapshot_still_current_in_tx(&mut reader, &aba_snapshot).await?);
    let guarded = load_snapshot_guarded_in_tx(&mut reader, owner)
        .await?
        .expect("stable guarded snapshot");
    assert_eq!(guarded.guard(), guard_in_tx(&mut reader, owner).await?);
    reader.commit().await?;

    // В REPEATABLE READ транзакция видит один старый снимок даже после коммита
    // писателя; страж внутри её снимка остаётся согласован со снимком.
    let mut rr =
        canterlot_hub::db::begin_with(&pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
    let old_guard = guard_in_tx(&mut rr, owner).await?;
    let old_rr_snapshot = load_snapshot_in_tx(&mut rr, owner).await?;
    let mut writer = pool.begin().await?;
    bump_config_generation_in_tx(&mut writer, owner).await?;
    writer.commit().await?;
    assert_eq!(old_guard, guard_in_tx(&mut rr, owner).await?);
    assert!(snapshot_still_current_in_tx(&mut rr, &old_rr_snapshot).await?);
    rr.commit().await?;
    let latest = snapshot(&pool, owner).await?;
    assert!(latest.config_generation > old_rr_snapshot.config_generation);

    // Поколение ключа от смены метки/каталога (даже A→B→A дважды) тоже
    // инвалидирует старый снимок без опоры на время.
    {
        let mut tx = pool.begin().await?;
        let g1 = bump_binding_generation_in_tx(&mut tx, owner, &key).await?;
        let g2 = bump_binding_generation_in_tx(&mut tx, owner, &key).await?;
        assert_eq!((g1, g2), (4, 5));
        tx.commit().await?;
    }
    let mut reader = pool.begin().await?;
    assert!(!snapshot_still_current_in_tx(&mut reader, &latest).await?);
    let newest = snapshot(&pool, owner).await?;
    assert_eq!(newest.generations.get(&key).copied(), Some(5));
    assert!(snapshot_still_current_in_tx(&mut reader, &newest).await?);
    reader.commit().await?;
    Ok(())
}

async fn override_write_rolls_back_in_transaction(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let pi_machine = new_machine(&pool, owner, "pi").await;
    let codex_machine = new_machine(&pool, owner, "codex").await;
    report(
        &pool,
        owner,
        pi_machine,
        vec![harness("pi", "pi", "owner", &["openai-codex/gpt-6.1"])],
    )
    .await;
    report(
        &pool,
        owner,
        codex_machine,
        vec![harness("codex", "codex", "owner", &["gpt-6.1"])],
    )
    .await;
    let key = BindingKey::new(
        pi_machine,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let target = BindingTarget::Pair(pair("codex", "owner"));
    let mut tx = pool.begin().await?;
    let change = set_override_in_tx(&mut tx, owner, &key, &target, 0).await?;
    assert_eq!(change.revision, 1);
    tx.rollback().await?;
    let snap = snapshot(&pool, owner).await?;
    assert_eq!(snap.binding_revision, 0);
    assert!(snap.overrides.is_empty());
    let mut tx = pool.begin().await?;
    set_override_in_tx(&mut tx, owner, &key, &target, 0).await?;
    tx.commit().await?;
    let snap = snapshot(&pool, owner).await?;
    assert_eq!(snap.binding_revision, 1);
    assert!(snap.overrides.contains_key(&key));
    Ok(())
}

async fn claim_revalidates_unlisted_pending_model_and_preserves_legacy(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let codex_model = "openai-codex/gpt-6.1-sol";
    let kimi_model = "kimi-coding/k3";
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model, kimi_model])],
    )
    .await;
    let (conversation, execution) =
        live_conversation(&pool, owner, machine, "pi", kimi_model).await;
    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(conversation)
        .bind(json!({"model": codex_model}))
        .execute(&pool)
        .await?;
    let input = submit_for(&pool, owner, conversation).await;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let payload_model: Option<String> =
        sqlx::query_scalar("select payload->'settings'->>'model' from commands where id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(payload_model.as_deref(), Some(codex_model));

    // Каталог убрал выбранную модель между выдачей и захватом; резерв Codex активен.
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[kimi_model])],
    )
    .await;
    let now = now();
    let reset = now + Duration::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
             weekly_observed_at,weekly_reserve_active,weekly_reserve_resets_at,updated_at)
         values('codex','work',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;

    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await).await?;
    assert!(
        claimed.is_none(),
        "an unlisted pending model must wait for revalidation instead of using the legacy path"
    );
    let (delivery, result, claimed_at, input_state, slot): DeferredStateRow = sqlx::query_as(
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
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        Some("model_unlisted")
    );
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        !holds.0.contains(&HoldReason::NoLiveExecution),
        "requeue for revalidation must not add NoLiveExecution: {holds:?}"
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 0);
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        proof, 1,
        "blocked pre-claim attempt is durably proven unsent"
    );

    // Следующая выдача отбрасывает негодную смену и проверяет реальный фолбэк.
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: retried,
        attempt: 2,
        ..
    } = outcome
    else {
        panic!("expected redispatch after revalidation, got {outcome:?}");
    };
    assert_eq!(retried, command_id);
    let pending: Value =
        sqlx::query_scalar("select pending_settings from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(pending.get("model").is_none(), "{pending}");
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert!(payload.pointer("/settings/model").is_none(), "{payload}");
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("the confirmed fallback is admitted");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, String, String, i32) = sqlx::query_as(
        "select target_kind,subscription,account,sent_model,dispatch_attempt
           from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        assignment,
        (
            "pair".into(),
            "kimi".into(),
            "work".into(),
            kimi_model.into(),
            2
        )
    );
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);

    // Реальная квитанция принятия и настоящий SJ-факт после повтора относятся к попытке 2.
    let fact_reset =
        DateTime::from_timestamp_millis((Utc::now() + Duration::hours(2)).timestamp_millis())
            .unwrap();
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
                body: Some(Body::InputAccepted(InputAccepted {
                    command_id: command_id.to_string(),
                    dispatch_attempt: 2,
                    machine_time_ms: Utc::now().timestamp_millis() as u64,
                    fork_cut: None,
                })),
            }),
        },
        JournalRecord {
            seq: 3,
            body: Some(RecordBody {
                body: Some(Body::LimitReached(LimitReached {
                    execution_id: execution.execution_id.to_string(),
                    provider: "pi".into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: fact_reset.timestamp_millis() as u64,
                    input_command_id: command_id.to_string(),
                    account: "work".into(),
                    model: String::new(),
                })),
            }),
        },
    ];
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &JournalRecords {
                    journal_id: Uuid::now_v7().to_string(),
                    records,
                },
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        holds.0.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                ..
            } if provider == "kimi" && account == "work" && window == "five_hour"
        )),
        "retry fact must create the Kimi pair hold: {:?}",
        holds.0
    );
    let wake: (String, String) = sqlx::query_as(
        "select payload->>'provider', payload->>'account' from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake, ("kimi".into(), "work".into()));
    let episode: (String, Option<DateTime<Utc>>) = sqlx::query_as(
        "select subscription,resets_at from quota_episodes
          where owner_id=$1 and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episode, ("kimi".into(), Some(fact_reset)));
    let snapshots: i64 = sqlx::query_scalar("select count(*) from limit_snapshots")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        snapshots, 0,
        "revalidating pending settings must not invent numeric usage"
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 1);

    // Настоящая старая модель без каталога не становится ожиданием: прежний путь сохранён.
    let (legacy_conv, _legacy_exec) =
        live_conversation(&pool, owner, machine, "pi", "legacy-model").await;
    let _legacy_input = submit_for(&pool, owner, legacy_conv).await;
    let outcome = dispatch_next(&pool, legacy_conv, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: legacy_command,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected legacy dispatch, got {outcome:?}");
    };
    let legacy_claim = outbox::claim_for_send(&pool, &command_row(&pool, legacy_command).await)
        .await?
        .expect("genuine legacy unknown remains allowed");
    assert!(legacy_claim.newly_claimed);
    let legacy_assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(legacy_command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(legacy_assignments, 0);
    Ok(())
}

async fn released_proven_unsent_assignment_conflict_requeues_new_attempt(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let codex_model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model])],
    )
    .await;
    let (conversation, execution) =
        live_conversation(&pool, owner, machine, "pi", codex_model).await;
    let _input = submit_for(&pool, owner, conversation).await;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let first = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("first claim");
    assert!(first.newly_claimed);
    let assignment1: (String, String) = sqlx::query_as(
        "select subscription,account from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment1, ("codex".into(), "work".into()));

    // Полный канал: захват доказанно не попал в транспорт и снимается.
    let command = outbox::to_proto(&first.row)?;
    let (full, _full_rx) = tokio::sync::mpsc::channel(1);
    full.try_send(Default::default()).unwrap();
    assert!(matches!(
        outbox::hand_off(&pool, &first.row, command, &full, true).await,
        outbox::HandOff::Full
    ));
    let claimed_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert!(claimed_at.is_none());
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);
    // Точный повтор после доказанно несостоявшейся отправки переигрывает прежнюю печать.
    let replay = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("released claim is retried");
    assert!(replay.newly_claimed);
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        proof, 0,
        "replayed stamped attempt is sent again under its stamp"
    );
    let assignment_count: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignment_count, 1);

    // Закрытый канал снимает захват; затем метка меняется work → other.
    let command = outbox::to_proto(&replay.row)?;
    let (closed, closed_rx) = tokio::sync::mpsc::channel(1);
    drop(closed_rx);
    assert!(matches!(
        outbox::hand_off(&pool, &replay.row, command, &closed, replay.newly_claimed).await,
        outbox::HandOff::Closed
    ));
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "other", &[codex_model])],
    )
    .await;
    let conflicted = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await).await?;
    assert!(
        conflicted.is_none(),
        "a changed target for a proven-unsent attempt is requeued, not skipped forever"
    );
    let (delivery, result, claimed_at, input_state, slot): DeferredStateRow = sqlx::query_as(
        "select c.delivery_state, c.result, c.dispatch_claimed_at, i.state, q.run_slot
           from commands c join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=c.conversation_id
          where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(delivery, "held");
    assert_eq!(input_state, "queued");
    assert_eq!(slot, "free");
    assert!(claimed_at.is_none());
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        Some("assignment_changed")
    );
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(!holds.0.contains(&HoldReason::NoLiveExecution));
    let attempts: Vec<i32> = sqlx::query_scalar(
        "select dispatch_attempt from quota_dispatch_assignments
          where command_id=$1 order by dispatch_attempt",
    )
    .bind(command_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(attempts, vec![1]);

    // Новая попытка проверяет новую цель и оставляет обе неизменяемые печати.
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: retried,
        attempt: 2,
        ..
    } = outcome
    else {
        panic!("expected redispatch, got {outcome:?}");
    };
    assert_eq!(retried, command_id);
    let second = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("new attempt claims with the new target");
    assert!(second.newly_claimed);
    let rows: Vec<(i32, String, String, String)> = sqlx::query_as(
        "select dispatch_attempt,target_kind,subscription,account
           from quota_dispatch_assignments where command_id=$1 order by dispatch_attempt",
    )
    .bind(command_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rows,
        vec![
            (1, "pair".into(), "codex".into(), "work".into()),
            (2, "pair".into(), "codex".into(), "other".into())
        ]
    );

    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);

    // Тот же путь освобождения после SessionChanged: прежняя попытка доказанно не ушла.
    outbox::test_release_claim(&pool, &second.row).await;
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 2);
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "third", &[codex_model])],
    )
    .await;
    let conflicted = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await).await?;
    assert!(conflicted.is_none());
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: retried,
        attempt: 3,
        ..
    } = outcome
    else {
        panic!("expected redispatch after session-changed release, got {outcome:?}");
    };
    assert_eq!(retried, command_id);
    let third = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("third attempt claims");
    assert!(third.newly_claimed);
    let latest: (String, String) = sqlx::query_as(
        "select subscription,account from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=3",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(latest, ("codex".into(), "third".into()));
    // Уже захваченная попытка остаётся одной и той же неизменяемой печатью и не переставляется.
    let claimed_replay = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("already-claimed attempt replays");
    assert!(!claimed_replay.newly_claimed);
    let total: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(total, 3);
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 2);

    // Принятие и настоящий SJ-факт относятся к последней отправленной попытке 3,
    // а старые доказанно неотправленные печати остаются неизменяемой историей.
    let fact_reset =
        DateTime::from_timestamp_millis((Utc::now() + Duration::hours(2)).timestamp_millis())
            .unwrap();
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
                body: Some(Body::InputAccepted(InputAccepted {
                    command_id: command_id.to_string(),
                    dispatch_attempt: 3,
                    machine_time_ms: Utc::now().timestamp_millis() as u64,
                    fork_cut: None,
                })),
            }),
        },
        JournalRecord {
            seq: 3,
            body: Some(RecordBody {
                body: Some(Body::LimitReached(LimitReached {
                    execution_id: execution.execution_id.to_string(),
                    provider: "pi".into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: fact_reset.timestamp_millis() as u64,
                    input_command_id: command_id.to_string(),
                    account: "third".into(),
                    model: String::new(),
                })),
            }),
        },
    ];
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &JournalRecords {
                    journal_id: Uuid::now_v7().to_string(),
                    records,
                },
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        holds.0.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                ..
            } if provider == "codex" && account == "third" && window == "five_hour"
        )),
        "retry fact must hold the current pair: {:?}",
        holds.0
    );
    let wake: (String, String) = sqlx::query_as(
        "select payload->>'provider', payload->>'account' from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake, ("codex".into(), "third".into()));
    let episode: (String, Option<DateTime<Utc>>) = sqlx::query_as(
        "select subscription,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='third'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episode, ("codex".into(), Some(fact_reset)));
    let stamps: Vec<(i32, String, String)> = sqlx::query_as(
        "select dispatch_attempt,subscription,account from quota_dispatch_assignments
          where command_id=$1 order by dispatch_attempt",
    )
    .bind(command_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        stamps,
        vec![
            (1, "codex".into(), "work".into()),
            (2, "codex".into(), "other".into()),
            (3, "codex".into(), "third".into())
        ]
    );
    Ok(())
}

async fn sj_foreign_second_record_does_not_roll_episode_or_timer(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    report(
        &pool,
        owner,
        machine,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    let (conversation, execution) =
        live_conversation(&pool, owner, machine, "codex", "gpt-6.1").await;
    let _input = submit_for(&pool, owner, conversation).await;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched { command_id, .. } = outcome else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("claim");
    assert!(claimed.newly_claimed);
    let t1 = DateTime::from_timestamp_millis((Utc::now() + Duration::hours(2)).timestamp_millis())
        .unwrap();
    let ingest = Ingest::new(pool.clone());
    let initial = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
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
                        provider: "codex".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: t1.timestamp_millis() as u64,
                        input_command_id: command_id.to_string(),
                        account: "work".into(),
                        model: String::new(),
                    })),
                }),
            },
        ],
    };
    assert_eq!(
        ingest
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &initial
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let (episode_id, episode_reset): (Uuid, Option<DateTime<Utc>>) = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episode_reset, Some(t1));
    let (wake_id, wake_at, wake_payload): (Uuid, DateTime<Utc>, Value) = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;

    // Вторая запись пачки — чужое исполнение с другим сроком сброса при том же
    // назначении на машине. Она не должна перекатить эпизод и таймер до проверки.
    let journal2 = Uuid::now_v7();
    let t2 = t1 + Duration::hours(1);
    let batch = JournalRecords {
        journal_id: journal2.to_string(),
        records: vec![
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
                        execution_id: Uuid::now_v7().to_string(),
                        provider: "codex".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: t2.timestamp_millis() as u64,
                        input_command_id: command_id.to_string(),
                        account: "work".into(),
                        model: String::new(),
                    })),
                }),
            },
        ],
    };
    let result = ingest
        .apply_batch(machine, &seed.credential_digest(), JournalKind::Sj, &batch)
        .await;
    assert!(
        matches!(result, Err(IngestError::ForeignExecution)),
        "foreign record must fail after a valid committed prefix"
    );
    let committed: i64 = sqlx::query_scalar(
        "select committed_seq from journal_cursors where machine_id=$1 and journal_id=$2",
    )
    .bind(machine)
    .bind(journal2)
    .fetch_one(&pool)
    .await?;
    assert_eq!(committed, 1, "valid prefix record still commits");
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_all(&pool)
    .await?;
    assert_eq!(active, vec![(episode_id, Some(t1))]);
    let total: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(owner)
        .fetch_one(&pool)
        .await?;
    assert_eq!(total, 1, "foreign record must not roll the episode");
    let (after_at, after_payload): (DateTime<Utc>, Value) =
        sqlx::query_as("select run_at,payload from scheduled_jobs where id=$1")
            .bind(wake_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(after_at, wake_at);
    assert_eq!(after_payload, wake_payload);
    Ok(())
}

async fn pi_text_stop_preserves_timed_shared_episode_without_numeric_usage(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let codex_model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        owner,
        machine,
        vec![
            harness("pi", "pi", "work", &[codex_model]),
            harness("codex", "codex", "work", &["gpt-6.1"]),
        ],
    )
    .await;
    let ingest = Ingest::new(pool.clone());
    let (native_conv, native_exec) =
        live_conversation(&pool, owner, machine, "codex", "gpt-6.1").await;
    let _native_input = submit_for(&pool, owner, native_conv).await;
    let outcome = dispatch_next(&pool, native_conv, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: native_command,
        ..
    } = outcome
    else {
        panic!("expected native dispatch, got {outcome:?}");
    };
    let native_claim = outbox::claim_for_send(&pool, &command_row(&pool, native_command).await)
        .await?
        .expect("native claim");
    assert!(native_claim.newly_claimed);
    let t1 = DateTime::from_timestamp_millis((Utc::now() + Duration::hours(2)).timestamp_millis())
        .unwrap();
    let native_batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: native_exec.execution_id.to_string(),
                        generation: native_exec.generation as u64,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::LimitReached(LimitReached {
                        execution_id: native_exec.execution_id.to_string(),
                        provider: "codex".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: t1.timestamp_millis() as u64,
                        input_command_id: native_command.to_string(),
                        account: "work".into(),
                        model: String::new(),
                    })),
                }),
            },
        ],
    };
    assert_eq!(
        ingest
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &native_batch
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let (episode_id, episode_reset): (Uuid, Option<DateTime<Utc>>) = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episode_reset, Some(t1));
    let native_holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(native_conv)
            .fetch_one(&pool)
            .await?;
    let native_wake: (Uuid, DateTime<Utc>, Value) = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(native_conv)
    .fetch_one(&pool)
    .await?;

    let (pi_conv, pi_exec) = live_conversation(&pool, owner, machine, "pi", codex_model).await;
    let _pi_input = submit_for(&pool, owner, pi_conv).await;
    let outcome = dispatch_next(&pool, pi_conv, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: pi_command,
        ..
    } = outcome
    else {
        panic!("expected Pi dispatch, got {outcome:?}");
    };
    let pi_claim = outbox::claim_for_send(&pool, &command_row(&pool, pi_command).await)
        .await?
        .expect("Pi claim");
    assert!(pi_claim.newly_claimed);
    let assignment: (String, String) = sqlx::query_as(
        "select subscription,account from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=1",
    )
    .bind(pi_command)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment, ("codex".into(), "work".into()));

    // Текстовый останов Pi без срока сброса и без чисел: общий эпизод и таймер
    // нативного Codex должны сохранить известный срок, а не стать NULL.
    let pi_batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: pi_exec.execution_id.to_string(),
                        generation: pi_exec.generation as u64,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::LimitReached(LimitReached {
                        execution_id: pi_exec.execution_id.to_string(),
                        provider: "pi".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: 0,
                        input_command_id: pi_command.to_string(),
                        account: "work".into(),
                        model: String::new(),
                    })),
                }),
            },
        ],
    };
    assert_eq!(
        ingest
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &pi_batch
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_all(&pool)
    .await?;
    assert_eq!(active, vec![(episode_id, Some(t1))]);
    let total: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(owner)
        .fetch_one(&pool)
        .await?;
    assert_eq!(total, 1, "text stop must not replace the timed episode");
    let snapshots: i64 = sqlx::query_scalar("select count(*) from limit_snapshots")
        .fetch_one(&pool)
        .await?;
    assert_eq!(snapshots, 0, "text-only stop must not invent numeric usage");
    let numeric: (Option<i32>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select five_hour_used_permille,five_hour_resets_at
           from provider_limits where provider='codex' and account='work'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(numeric, (None, None));
    let free: i64 = sqlx::query_scalar("select count(*) from free_tier_exhaustions")
        .fetch_one(&pool)
        .await?;
    assert_eq!(free, 0);
    let after_native_holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(native_conv)
            .fetch_one(&pool)
            .await?;
    assert_eq!(after_native_holds.0, native_holds.0);
    let after_wake: (DateTime<Utc>, Value) =
        sqlx::query_as("select run_at,payload from scheduled_jobs where id=$1")
            .bind(native_wake.0)
            .fetch_one(&pool)
            .await?;
    assert_eq!(after_wake, (native_wake.1, native_wake.2));
    let (pi_pauses, pi_holds): (Json<Vec<PauseReason>>, Json<Vec<HoldReason>>) = sqlx::query_as(
        "select pause_reasons,hold_reasons from queue_state where conversation_id=$1",
    )
    .bind(pi_conv)
    .fetch_one(&pool)
    .await?;
    assert!(
        !pi_holds
            .0
            .iter()
            .any(|hold| matches!(hold, HoldReason::QuotaExhausted { .. }))
    );
    assert!(matches!(
        pi_pauses.0.as_slice(),
        [PauseReason::LimitReached {
            provider: Some(provider), window: Some(window), resets_at: None, ..
        }] if provider == "pi" && window == "five_hour"
    ));
    assert!(matches!(
        crunch::resume_at_reset(
            &pool,
            owner,
            pi_conv,
            "arm-pi",
            &LimitsConfig::default(),
            now(),
            Uuid::now_v7(),
        )
        .await,
        Err(crunch::CrunchError::InvalidState)
    ));
    let continued =
        delivery::control::continue_queue(&pool, owner, pi_conv, "continue-pi", Uuid::now_v7())
            .await?;
    assert_eq!(continued.removed, pi_pauses.0);
    assert!(continued.remaining.is_empty());
    Ok(())
}

async fn mixed_stamped_and_unstamped_attempts_do_not_lie_about_late_fact(
    pool: PgPool,
) -> TestResult {
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "mixed-late").await;
    let codex_model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model])],
    )
    .await;
    let (conversation, execution) =
        live_conversation(&pool, owner, machine, "pi", codex_model).await;
    let _input = submit_for(&pool, owner, conversation).await;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let first = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("first claim");
    assert!(first.newly_claimed);
    let assignment: (String, String) = sqlx::query_as(
        "select subscription,account from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment, ("codex".into(), "work".into()));

    // Попытка 1 подтверждена и назначена; затем она отозвана, а попытка 2 идёт
    // старым путём без печати. Пока текущая попытка не отправлена, факт мог быть
    // только от попытки 1; после её захвата различать нечем.
    let withdrawn = receipts::apply_input_receipt(
        &pool,
        command_id,
        1,
        InputReceipt::Withdrawn,
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(withdrawn, ApplyOutcome::Applied { .. }));
    sqlx::query("update conversations set model='legacy-model' where id=$1")
        .bind(conversation)
        .execute(&pool)
        .await?;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: retried,
        attempt: 2,
        ..
    } = outcome
    else {
        panic!("expected second attempt, got {outcome:?}");
    };
    assert_eq!(retried, command_id);
    let mut conn = pool.acquire().await?;
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, command_id).await?,
        CommandAssignment::Ambiguous,
        "a withdrawn stamped attempt is not proven to have sent"
    );
    drop(conn);
    let second = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("legacy attempt is admitted");
    assert!(second.newly_claimed);
    let mut conn = pool.acquire().await?;
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, command_id).await?,
        CommandAssignment::Ambiguous
    );
    drop(conn);

    let now = now();
    let reset = now + Duration::hours(1);
    let before_snapshots: i64 = sqlx::query_scalar("select count(*) from limit_snapshots")
        .fetch_one(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        owner,
        &execution_ref(execution.execution_id, conversation, machine),
        &LimitReached {
            execution_id: execution.execution_id.to_string(),
            provider: "pi".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: reset.timestamp_millis() as u64,
            input_command_id: command_id.to_string(),
            account: "work".into(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(effect, limits::LimitReachedEffect::Stale);
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(!holds.0.iter().any(|hold| matches!(
        hold,
        HoldReason::QuotaExhausted { .. } | HoldReason::WeeklyReserve { .. }
    )));
    let after_snapshots: i64 = sqlx::query_scalar("select count(*) from limit_snapshots")
        .fetch_one(&pool)
        .await?;
    assert_eq!(after_snapshots, before_snapshots);
    let wakes: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs where conversation_id=$1 and kind='wake'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wakes, 0);
    let events: i64 = sqlx::query_scalar("select count(*) from events where kind='limit_reached'")
        .fetch_one(&pool)
        .await?;
    assert_eq!(events, 0);
    let free: i64 = sqlx::query_scalar("select count(*) from free_tier_exhaustions")
        .fetch_one(&pool)
        .await?;
    assert_eq!(free, 0);
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 1);

    // Без доказанного префикса отзыв попытки не делает старую печать однозначной.
    let withdrawn = receipts::apply_input_receipt(
        &pool,
        command_id,
        2,
        InputReceipt::Withdrawn,
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(withdrawn, ApplyOutcome::Applied { .. }));
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 0, "worker withdrawal is not local pre-claim proof");
    let mut conn = pool.acquire().await?;
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, command_id).await?,
        CommandAssignment::Ambiguous
    );
    Ok(())
}

async fn shared_assignment_overlap_suppresses_exact_weekly_delta_without_changing_tokens(
    pool: PgPool,
) -> TestResult {
    let codex_model = "openai-codex/gpt-6.1-sol";
    let api_model = "openai/gpt-api";

    // Pi openai-codex и нативный Codex тратят одну пару codex/work.
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "runs-shared").await;
    report(
        &pool,
        owner,
        machine,
        vec![
            harness("pi", "pi", "work", &[codex_model]),
            harness("codex", "codex", "work", &["gpt-6.1"]),
        ],
    )
    .await;
    let (native_conv, native_exec, native_cmd) =
        live_claimed_command(&pool, owner, machine, "codex", "gpt-6.1").await;
    let (pi_conv, pi_exec, pi_cmd) =
        live_claimed_command(&pool, owner, machine, "pi", codex_model).await;
    let base =
        DateTime::from_timestamp_millis((now() - Duration::hours(3)).timestamp_millis()).unwrap();
    let reset = base + Duration::days(3);
    set_weekly_reading(&pool, "codex", "work", 701, reset, base).await;
    start_run(&pool, native_cmd, native_exec, native_conv, machine, base).await?;
    start_run(
        &pool,
        pi_cmd,
        pi_exec,
        pi_conv,
        machine,
        base + Duration::seconds(1),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "codex",
        "work",
        703,
        reset,
        base + Duration::seconds(2),
    )
    .await;
    finish_run(
        &pool,
        pi_cmd,
        execution_ref(pi_exec, pi_conv, machine),
        base + Duration::seconds(4),
        3000,
        codex_model,
    )
    .await?;
    finish_run(
        &pool,
        native_cmd,
        execution_ref(native_exec, native_conv, machine),
        base + Duration::seconds(5),
        5000,
        "gpt-6.1",
    )
    .await?;
    let overlapped: (bool, bool) = sqlx::query_as(
        "select
           (select overlapped from runs where input_command_id=$1),
           (select overlapped from runs where input_command_id=$2)",
    )
    .bind(native_cmd)
    .bind(pi_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(overlapped, (true, true));
    let mut conn = pool.acquire().await?;
    let costs = history::run_costs(&mut conn, native_conv, &[native_cmd]).await?;
    let limit = costs[0].limit.as_ref().expect("native weekly limit");
    assert_eq!(limit.weekly_delta_permille, 2);
    assert!(
        !limit.exact,
        "shared Pi/Codex overlap must suppress exact native delta"
    );
    let rows = limits::usage_by_day(
        &pool,
        owner,
        None,
        base - Duration::minutes(1),
        base + Duration::minutes(1),
        "UTC",
    )
    .await?;
    assert!(
        rows.iter()
            .any(|row| row.provider == "pi" && row.model == codex_model && row.input_tokens == 10)
    );
    assert!(
        rows.iter()
            .any(|row| row.provider == "codex" && row.model == "gpt-6.1" && row.input_tokens == 10)
    );
    assert_eq!(rows.iter().map(|row| row.input_tokens).sum::<i64>(), 20);
    assert_eq!(rows.iter().map(|row| row.output_tokens).sum::<i64>(), 40);
    let native_usage = rows
        .iter()
        .find(|row| row.provider == "codex" && row.model == "gpt-6.1")
        .unwrap();
    assert_eq!(native_usage.weekly_delta_permille, 0);

    // Неопределённая атрибуция (одна печать и неподписанная отправленная попытка)
    // тоже не даёт считать нативный прирост точным.
    let owner_u = new_owner(&pool).await;
    let machine_u = new_machine(&pool, owner_u, "runs-uncertain").await;
    report(
        &pool,
        owner_u,
        machine_u,
        vec![
            harness("pi", "pi", "work", &[api_model]),
            harness("codex", "codex", "work", &["gpt-6.1"]),
        ],
    )
    .await;
    let (codex_conv_u, codex_exec_u, codex_cmd_u) =
        live_claimed_command(&pool, owner_u, machine_u, "codex", "gpt-6.1").await;
    let (mixed_conv_u, mixed_exec_u, mixed_cmd_u) =
        live_claimed_command(&pool, owner_u, machine_u, "pi", api_model).await;
    let withdrawn = receipts::apply_input_receipt(
        &pool,
        mixed_cmd_u,
        1,
        InputReceipt::Withdrawn,
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(withdrawn, ApplyOutcome::Applied { .. }));
    sqlx::query("update conversations set model='legacy-model' where id=$1")
        .bind(mixed_conv_u)
        .execute(&pool)
        .await?;
    let outcome = dispatch_next(&pool, mixed_conv_u, gate(), Uuid::now_v7()).await?;
    assert!(matches!(
        outcome,
        DispatchOutcome::Dispatched { attempt: 2, .. }
    ));
    let second = outbox::claim_for_send(&pool, &command_row(&pool, mixed_cmd_u).await)
        .await?
        .expect("unstamped legacy attempt claims");
    assert!(second.newly_claimed);
    let base_u =
        DateTime::from_timestamp_millis((now() - Duration::hours(2)).timestamp_millis()).unwrap();
    let reset_u = base_u + Duration::days(3);
    set_weekly_reading(&pool, "codex", "work", 701, reset_u, base_u).await;
    start_run(
        &pool,
        codex_cmd_u,
        codex_exec_u,
        codex_conv_u,
        machine_u,
        base_u,
    )
    .await?;
    start_run(
        &pool,
        mixed_cmd_u,
        mixed_exec_u,
        mixed_conv_u,
        machine_u,
        base_u + Duration::seconds(1),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "codex",
        "work",
        703,
        reset_u,
        base_u + Duration::seconds(2),
    )
    .await;
    finish_run(
        &pool,
        mixed_cmd_u,
        execution_ref(mixed_exec_u, mixed_conv_u, machine_u),
        base_u + Duration::seconds(4),
        3000,
        "legacy-model",
    )
    .await?;
    finish_run(
        &pool,
        codex_cmd_u,
        execution_ref(codex_exec_u, codex_conv_u, machine_u),
        base_u + Duration::seconds(5),
        5000,
        "gpt-6.1",
    )
    .await?;
    let mixed_overlap: (bool, bool) = sqlx::query_as(
        "select
           (select overlapped from runs where input_command_id=$1),
           (select overlapped from runs where input_command_id=$2)",
    )
    .bind(codex_cmd_u)
    .bind(mixed_cmd_u)
    .fetch_one(&pool)
    .await?;
    assert_eq!(mixed_overlap, (true, true));
    let mut conn = pool.acquire().await?;
    let costs = history::run_costs(&mut conn, codex_conv_u, &[codex_cmd_u]).await?;
    let limit = costs[0].limit.as_ref().expect("codex weekly limit");
    assert_eq!(limit.weekly_delta_permille, 2);
    assert!(
        !limit.exact,
        "uncertain attribution must suppress exact delta"
    );

    // Независимый API и другая учётная запись не считаются перекрытием общей пары.
    let owner_i = new_owner(&pool).await;
    let machine_i = new_machine(&pool, owner_i, "runs-independent").await;
    report(
        &pool,
        owner_i,
        machine_i,
        vec![
            harness("pi", "pi", "work", &[codex_model, api_model]),
            harness("codex", "codex", "work", &["gpt-6.1"]),
        ],
    )
    .await;
    let machine_other = new_machine(&pool, owner_i, "runs-other-account").await;
    report(
        &pool,
        owner_i,
        machine_other,
        vec![harness("codex", "codex", "other", &["gpt-6.1"])],
    )
    .await;
    let (work_conv, work_exec, work_cmd) =
        live_claimed_command(&pool, owner_i, machine_i, "codex", "gpt-6.1").await;
    let (api_conv, api_exec, api_cmd) =
        live_claimed_command(&pool, owner_i, machine_i, "pi", api_model).await;
    let api_target: String = sqlx::query_scalar(
        "select target_kind from quota_dispatch_assignments where command_id=$1",
    )
    .bind(api_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(api_target, "outside");
    let (other_conv, other_exec, other_cmd) =
        live_claimed_command(&pool, owner_i, machine_other, "codex", "gpt-6.1").await;
    let base_i =
        DateTime::from_timestamp_millis((now() - Duration::hours(1)).timestamp_millis()).unwrap();
    let reset_i = base_i + Duration::days(3);
    set_weekly_reading(&pool, "codex", "work", 701, reset_i, base_i).await;
    set_weekly_reading(&pool, "codex", "other", 500, reset_i, base_i).await;
    start_run(&pool, work_cmd, work_exec, work_conv, machine_i, base_i).await?;
    start_run(
        &pool,
        api_cmd,
        api_exec,
        api_conv,
        machine_i,
        base_i + Duration::seconds(1),
    )
    .await?;
    start_run(
        &pool,
        other_cmd,
        other_exec,
        other_conv,
        machine_other,
        base_i + Duration::seconds(1),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "codex",
        "work",
        703,
        reset_i,
        base_i + Duration::seconds(2),
    )
    .await;
    set_weekly_reading(
        &pool,
        "codex",
        "other",
        501,
        reset_i,
        base_i + Duration::seconds(2),
    )
    .await;
    finish_run(
        &pool,
        api_cmd,
        execution_ref(api_exec, api_conv, machine_i),
        base_i + Duration::seconds(3),
        2000,
        api_model,
    )
    .await?;
    finish_run(
        &pool,
        work_cmd,
        execution_ref(work_exec, work_conv, machine_i),
        base_i + Duration::seconds(4),
        4000,
        "gpt-6.1",
    )
    .await?;
    finish_run(
        &pool,
        other_cmd,
        execution_ref(other_exec, other_conv, machine_other),
        base_i + Duration::seconds(4),
        3000,
        "gpt-6.1",
    )
    .await?;
    let overlap_flags: (bool, bool, bool) = sqlx::query_as(
        "select
           (select overlapped from runs where input_command_id=$1),
           (select overlapped from runs where input_command_id=$2),
           (select overlapped from runs where input_command_id=$3)",
    )
    .bind(work_cmd)
    .bind(api_cmd)
    .bind(other_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(overlap_flags, (false, false, false));
    let mut conn = pool.acquire().await?;
    let work_costs = history::run_costs(&mut conn, work_conv, &[work_cmd]).await?;
    let work_limit = work_costs[0].limit.as_ref().expect("work weekly limit");
    assert_eq!(work_limit.weekly_delta_permille, 2);
    assert!(work_limit.exact);
    let other_costs = history::run_costs(&mut conn, other_conv, &[other_cmd]).await?;
    let other_limit = other_costs[0].limit.as_ref().expect("other weekly limit");
    assert_eq!(other_limit.weekly_delta_permille, 1);
    assert!(other_limit.exact);
    let api_costs = history::run_costs(&mut conn, api_conv, &[api_cmd]).await?;
    assert!(api_costs[0].limit.is_none());
    let rows = limits::usage_by_day(
        &pool,
        owner_i,
        None,
        base_i - Duration::minutes(1),
        base_i + Duration::minutes(1),
        "UTC",
    )
    .await?;
    assert_eq!(rows.iter().map(|row| row.input_tokens).sum::<i64>(), 30);
    assert_eq!(rows.iter().map(|row| row.output_tokens).sum::<i64>(), 60);
    assert!(
        rows.iter()
            .any(|row| row.provider == "pi" && row.model == api_model)
    );
    assert!(
        rows.iter()
            .any(|row| row.provider == "codex" && row.model == "gpt-6.1")
    );
    Ok(())
}

async fn blocked_preclaim_retry_is_attributed_to_real_retry_fact(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let codex_model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model])],
    )
    .await;
    let (conversation, execution) =
        live_conversation(&pool, owner, machine, "pi", codex_model).await;
    let _input = submit_for(&pool, owner, conversation).await;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let now = now();
    let reset = now + Duration::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
             weekly_observed_at,weekly_reserve_active,weekly_reserve_resets_at,updated_at)
         values('codex','work',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await?;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await).await?;
    assert!(
        claimed.is_none(),
        "active weekly reserve blocks first claim"
    );
    let (delivery, result, input_state, slot): BlockedStateRow = sqlx::query_as(
        "select c.delivery_state, c.result, i.state, q.run_slot
           from commands c join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=c.conversation_id
          where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (delivery.as_str(), input_state.as_str(), slot.as_str()),
        ("held", "queued", "free")
    );
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        Some("quota_hold")
    );
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 0);
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(!holds.0.contains(&HoldReason::NoLiveExecution));

    sqlx::query(
        "update provider_limits
            set weekly_reserve_active=false, weekly_reserve_resets_at=null,
                weekly_used_permille=100, weekly_low_count=0, weekly_low_at=null
          where provider='codex' and account='work'",
    )
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let released = crunch::reconcile_after_report_in_tx(
        &mut tx,
        owner,
        &[],
        now + Duration::seconds(1),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(released.contains(&conversation));

    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: retried,
        attempt: 2,
        ..
    } = outcome
    else {
        panic!("expected retry dispatch, got {outcome:?}");
    };
    assert_eq!(retried, command_id);
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("retry claim is admitted");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, i32) = sqlx::query_as(
        "select subscription,account,dispatch_attempt from quota_dispatch_assignments
          where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(assignment, ("codex".into(), "work".into(), 2));
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);

    let fact_reset =
        DateTime::from_timestamp_millis((Utc::now() + Duration::hours(2)).timestamp_millis())
            .unwrap();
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
                body: Some(Body::InputAccepted(InputAccepted {
                    command_id: command_id.to_string(),
                    dispatch_attempt: 2,
                    machine_time_ms: Utc::now().timestamp_millis() as u64,
                    fork_cut: None,
                })),
            }),
        },
        JournalRecord {
            seq: 3,
            body: Some(RecordBody {
                body: Some(Body::LimitReached(LimitReached {
                    execution_id: execution.execution_id.to_string(),
                    provider: "pi".into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: fact_reset.timestamp_millis() as u64,
                    input_command_id: command_id.to_string(),
                    account: "work".into(),
                    model: String::new(),
                })),
            }),
        },
    ];
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &JournalRecords {
                    journal_id: Uuid::now_v7().to_string(),
                    records,
                },
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        holds.0.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                ..
            } if provider == "codex" && account == "work" && window == "five_hour"
        )),
        "retry fact must create the pair hold: {:?}",
        holds.0
    );
    let wake: (String, String) = sqlx::query_as(
        "select payload->>'provider', payload->>'account' from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake, ("codex".into(), "work".into()));
    let episode: (String, Option<DateTime<Utc>>) = sqlx::query_as(
        "select subscription,resets_at from quota_episodes
          where owner_id=$1 and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episode, ("codex".into(), Some(fact_reset)));

    // Контроль: чужая учётная запись того же факта остаётся устаревшей без побочных эффектов.
    let mut tx = pool.begin().await?;
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        owner,
        &execution_ref(execution.execution_id, conversation, machine),
        &LimitReached {
            execution_id: execution.execution_id.to_string(),
            provider: "pi".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: (fact_reset + Duration::minutes(5)).timestamp_millis() as u64,
            input_command_id: command_id.to_string(),
            account: "other".into(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        now + Duration::seconds(2),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(effect, limits::LimitReachedEffect::Stale);
    let snapshots: i64 = sqlx::query_scalar("select count(*) from limit_snapshots")
        .fetch_one(&pool)
        .await?;
    assert_eq!(snapshots, 0);
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 1);
    Ok(())
}

async fn released_stamped_command_legacy_retry_never_uses_old_stamp(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let codex_model = "openai-codex/gpt-6.1-sol";
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model])],
    )
    .await;
    let (conversation, execution) =
        live_conversation(&pool, owner, machine, "pi", codex_model).await;
    let _input = submit_for(&pool, owner, conversation).await;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let first = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("first claim");
    assert!(first.newly_claimed);
    let command = outbox::to_proto(&first.row)?;
    let (closed, closed_rx) = tokio::sync::mpsc::channel(1);
    drop(closed_rx);
    assert!(matches!(
        outbox::hand_off(&pool, &first.row, command, &closed, first.newly_claimed).await,
        outbox::HandOff::Closed
    ));
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);
    sqlx::query("update conversations set model='legacy-model' where id=$1")
        .bind(conversation)
        .execute(&pool)
        .await?;
    let blocked = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await).await?;
    assert!(
        blocked.is_none(),
        "released stamped attempt must not be reused by the unstamped legacy path"
    );
    let result: Option<Value> = sqlx::query_scalar("select result from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        Some("released_attempt_reused")
    );
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: retried,
        attempt: 2,
        ..
    } = outcome
    else {
        panic!("expected legacy redispatch, got {outcome:?}");
    };
    assert_eq!(retried, command_id);
    let legacy = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("legacy path claims the new attempt");
    assert!(legacy.newly_claimed);
    let proof: i32 = sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(proof, 1);
    let stamps: Vec<(i32, String, String)> = sqlx::query_as(
        "select dispatch_attempt,subscription,account from quota_dispatch_assignments
          where command_id=$1 order by dispatch_attempt",
    )
    .bind(command_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(stamps, vec![(1, "codex".into(), "work".into())]);

    let fact_reset =
        DateTime::from_timestamp_millis((Utc::now() + Duration::hours(2)).timestamp_millis())
            .unwrap();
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
                body: Some(Body::InputAccepted(InputAccepted {
                    command_id: command_id.to_string(),
                    dispatch_attempt: 2,
                    machine_time_ms: Utc::now().timestamp_millis() as u64,
                    fork_cut: None,
                })),
            }),
        },
        JournalRecord {
            seq: 3,
            body: Some(RecordBody {
                body: Some(Body::LimitReached(LimitReached {
                    execution_id: execution.execution_id.to_string(),
                    provider: "pi".into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: fact_reset.timestamp_millis() as u64,
                    input_command_id: command_id.to_string(),
                    account: "work".into(),
                    model: String::new(),
                })),
            }),
        },
    ];
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &JournalRecords {
                    journal_id: Uuid::now_v7().to_string(),
                    records,
                },
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        holds.0.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                ..
            } if provider == "pi" && account == "work" && window == "five_hour"
        )),
        "legacy path holds physical Pi, not the released stamp pair: {:?}",
        holds.0
    );
    assert!(!holds.0.iter().any(|hold| matches!(
        hold,
        HoldReason::QuotaExhausted { provider, .. } if provider == "codex"
    )));
    let wake: (String, String) = sqlx::query_as(
        "select payload->>'provider', payload->>'account' from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake, ("pi".into(), "work".into()));
    let episodes: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(owner)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        episodes, 0,
        "old released stamp must not create pair episode"
    );
    let stamps: Vec<(i32, String, String)> = sqlx::query_as(
        "select dispatch_attempt,subscription,account from quota_dispatch_assignments
          where command_id=$1 order by dispatch_attempt",
    )
    .bind(command_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(stamps, vec![(1, "codex".into(), "work".into())]);
    Ok(())
}

async fn overlap_locks_only_relevant_runs(pool: PgPool) -> TestResult {
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "overlap-lock").await;
    report(
        &pool,
        owner,
        machine,
        vec![
            harness("synthetic", "claude", "owner", &["synthetic-small"]),
            harness("codex", "codex", "work", &["gpt-6.1"]),
        ],
    )
    .await;
    let (codex_conv, codex_exec, codex_cmd) =
        live_claimed_command(&pool, owner, machine, "codex", "gpt-6.1").await;
    let (claude_conv, claude_exec, claude_cmd) =
        live_claimed_command(&pool, owner, machine, "synthetic", "synthetic-small").await;
    let (next_conv, next_exec, next_cmd) =
        live_claimed_command(&pool, owner, machine, "codex", "gpt-6.1").await;
    let base =
        DateTime::from_timestamp_millis((now() - Duration::hours(1)).timestamp_millis()).unwrap();
    start_run(&pool, claude_cmd, claude_exec, claude_conv, machine, base).await?;
    start_run(
        &pool,
        codex_cmd,
        codex_exec,
        codex_conv,
        machine,
        base + Duration::seconds(1),
    )
    .await?;

    let mut tx = pool.begin().await?;
    runs::start_in_tx(
        &mut tx,
        next_cmd,
        &execution_ref(next_exec, next_conv, machine),
        base + Duration::seconds(2),
        base + Duration::seconds(2),
    )
    .await?;
    let mut observer = pool.acquire().await?;
    let unrelated: Option<Uuid> = sqlx::query_scalar(
        "select input_command_id from runs where input_command_id=$1 for update nowait",
    )
    .bind(claude_cmd)
    .fetch_optional(&mut *observer)
    .await?;
    assert_eq!(
        unrelated,
        Some(claude_cmd),
        "unrelated subscription run must stay unlocked"
    );
    let locked = sqlx::query_scalar::<_, Uuid>(
        "select input_command_id from runs where input_command_id=$1 for update nowait",
    )
    .bind(codex_cmd)
    .fetch_optional(&mut *observer)
    .await;
    match locked {
        Err(sqlx::Error::Database(db)) => {
            assert_eq!(
                db.code().as_deref(),
                Some("55P03"),
                "same pair run is locked"
            );
        }
        other => panic!("relevant same-pair run must be locked, got {other:?}"),
    }
    drop(observer);
    tx.rollback().await?;

    let mut tx = pool.begin().await?;
    let fact = RunFinished {
        execution_id: codex_exec.to_string(),
        input_command_id: codex_cmd.to_string(),
        duration_ms: 5000,
        ..Default::default()
    };
    runs::finish_in_tx(
        &mut tx,
        &fact,
        &execution_ref(codex_exec, codex_conv, machine),
        base + Duration::seconds(6),
        base + Duration::seconds(6),
        &canterlot_hub::pricing::PriceBook::default(),
    )
    .await?;
    let mut observer = pool.acquire().await?;
    let unrelated: Option<Uuid> = sqlx::query_scalar(
        "select input_command_id from runs where input_command_id=$1 for update nowait",
    )
    .bind(claude_cmd)
    .fetch_optional(&mut *observer)
    .await?;
    assert_eq!(
        unrelated,
        Some(claude_cmd),
        "finish must not lock an unrelated subscription run"
    );
    drop(observer);
    tx.rollback().await?;
    Ok(())
}

async fn opencode_go_and_outside_attribute_weekly_samples_by_assignment(
    pool: PgPool,
) -> TestResult {
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "runs-opencode").await;
    report(
        &pool,
        owner,
        machine,
        vec![harness(
            "opencode",
            "opencode",
            "work",
            &["opencode-go/x", "openai/x"],
        )],
    )
    .await;
    let (go_conv, go_exec, go_cmd) =
        live_claimed_command(&pool, owner, machine, "opencode", "opencode-go/x").await;
    let (api_conv, api_exec, api_cmd) =
        live_claimed_command(&pool, owner, machine, "opencode", "openai/x").await;
    let go_target: (String, String) = sqlx::query_as(
        "select target_kind,subscription from quota_dispatch_assignments where command_id=$1",
    )
    .bind(go_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(go_target, ("pair".into(), "opencode".into()));
    let api_target: String = sqlx::query_scalar(
        "select target_kind from quota_dispatch_assignments where command_id=$1",
    )
    .bind(api_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(api_target, "outside");
    let base =
        DateTime::from_timestamp_millis((now() - Duration::hours(1)).timestamp_millis()).unwrap();
    let reset = base + Duration::days(3);
    set_weekly_reading(&pool, "opencode", "work", 701, reset, base).await;
    start_run(&pool, go_cmd, go_exec, go_conv, machine, base).await?;
    start_run(
        &pool,
        api_cmd,
        api_exec,
        api_conv,
        machine,
        base + Duration::seconds(1),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "opencode",
        "work",
        703,
        reset,
        base + Duration::seconds(2),
    )
    .await;
    finish_run(
        &pool,
        api_cmd,
        execution_ref(api_exec, api_conv, machine),
        base + Duration::seconds(3),
        2000,
        "openai/x",
    )
    .await?;
    finish_run(
        &pool,
        go_cmd,
        execution_ref(go_exec, go_conv, machine),
        base + Duration::seconds(4),
        4000,
        "opencode-go/x",
    )
    .await?;
    let go_samples: (Option<i32>, Option<i32>, bool, bool) = sqlx::query_as(
        "select weekly_before_permille,weekly_after_permille,exact,overlapped
           from runs where input_command_id=$1",
    )
    .bind(go_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(go_samples, (Some(701), Some(703), true, false));
    let api_samples: (Option<i32>, Option<i32>, bool, bool) = sqlx::query_as(
        "select weekly_before_permille,weekly_after_permille,exact,overlapped
           from runs where input_command_id=$1",
    )
    .bind(api_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        api_samples,
        (None, None, true, false),
        "proved Outside run must not take physical weekly samples"
    );
    let mut conn = pool.acquire().await?;
    let go_costs = history::run_costs(&mut conn, go_conv, &[go_cmd]).await?;
    let go_limit = go_costs[0].limit.as_ref().expect("Go weekly limit");
    assert_eq!(go_limit.weekly_delta_permille, 2);
    assert!(go_limit.exact);
    let api_costs = history::run_costs(&mut conn, api_conv, &[api_cmd]).await?;
    assert!(
        api_costs[0].limit.is_none(),
        "API-only run has no Go RunLimit"
    );
    let rows = limits::usage_by_day(
        &pool,
        owner,
        None,
        base - Duration::minutes(1),
        base + Duration::minutes(1),
        "UTC",
    )
    .await?;
    let go_row = rows
        .iter()
        .find(|row| row.model == "opencode-go/x")
        .expect("Go usage row");
    assert_eq!(go_row.weekly_delta_permille, 2);
    assert_eq!((go_row.input_tokens, go_row.output_tokens), (10, 20));
    let api_row = rows
        .iter()
        .find(|row| row.model == "openai/x")
        .expect("API usage row");
    assert_eq!(api_row.weekly_delta_permille, 0);
    assert_eq!((api_row.input_tokens, api_row.output_tokens), (10, 20));
    assert!(
        rows.iter()
            .all(|row| row.provider == "opencode" && row.account == "work")
    );
    assert_eq!(rows.iter().map(|row| row.input_tokens).sum::<i64>(), 20);
    assert_eq!(rows.iter().map(|row| row.output_tokens).sum::<i64>(), 40);

    // Ручная привязка на другую учётную запись не приписывает физические показания work.
    let owner2 = new_owner(&pool).await;
    let main = new_machine(&pool, owner2, "runs-manual-main").await;
    let other = new_machine(&pool, owner2, "runs-manual-other").await;
    report(
        &pool,
        owner2,
        main,
        vec![harness("opencode", "opencode", "work", &["openai/x"])],
    )
    .await;
    report(
        &pool,
        owner2,
        other,
        vec![harness("opencode", "opencode", "other", &["openai/x"])],
    )
    .await;
    let key = BindingKey::new(main, "opencode", ProviderGroup::Prefix("openai".into()))?;
    let target = BindingTarget::Pair(QuotaPair::new("opencode", "other")?);
    let mut tx = pool.begin().await?;
    set_override_in_tx(&mut tx, owner2, &key, &target, 0).await?;
    tx.commit().await?;
    let (conv, exec, cmd) = live_claimed_command(&pool, owner2, main, "opencode", "openai/x").await;
    let target_pair: (String, String, String) = sqlx::query_as(
        "select target_kind,subscription,account from quota_dispatch_assignments where command_id=$1",
    )
    .bind(cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        target_pair,
        ("pair".into(), "opencode".into(), "other".into())
    );
    let base2 =
        DateTime::from_timestamp_millis((now() - Duration::hours(2)).timestamp_millis()).unwrap();
    let reset2 = base2 + Duration::days(3);
    set_weekly_reading(&pool, "opencode", "work", 701, reset2, base2).await;
    start_run(&pool, cmd, exec, conv, main, base2).await?;
    set_weekly_reading(
        &pool,
        "opencode",
        "work",
        703,
        reset2,
        base2 + Duration::seconds(2),
    )
    .await;
    finish_run(
        &pool,
        cmd,
        execution_ref(exec, conv, main),
        base2 + Duration::seconds(4),
        4000,
        "openai/x",
    )
    .await?;
    let samples: (Option<i32>, Option<i32>, bool, bool) = sqlx::query_as(
        "select weekly_before_permille,weekly_after_permille,exact,overlapped
           from runs where input_command_id=$1",
    )
    .bind(cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        samples,
        (None, None, true, false),
        "manual pair/account mismatch must not take physical work samples"
    );
    let mut conn = pool.acquire().await?;
    let costs = history::run_costs(&mut conn, conv, &[cmd]).await?;
    assert!(costs[0].limit.is_none());
    let rows = limits::usage_by_day(
        &pool,
        owner2,
        None,
        base2 - Duration::minutes(1),
        base2 + Duration::minutes(1),
        "UTC",
    )
    .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].weekly_delta_permille, 0);
    assert_eq!((rows[0].input_tokens, rows[0].output_tokens), (10, 20));
    Ok(())
}

async fn filtered_pi_prefix_aba_rejects_late_stamped_fact(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let codex_model = "openai-codex/gpt-6.1-sol";
    let kimi_model = "kimi-coding/k3";
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model, kimi_model])],
    )
    .await;
    let control_machine = new_machine(&pool, owner, "aba-control").await;
    report(
        &pool,
        owner,
        control_machine,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    let control_key = BindingKey::new(control_machine, "codex", ProviderGroup::Native)?;
    let control_generation = binding_generation(&pool, owner, &control_key).await?;

    let (conversation, execution) =
        live_conversation(&pool, owner, machine, "pi", codex_model).await;
    let _input = submit_for(&pool, owner, conversation).await;
    let outcome = dispatch_next(&pool, conversation, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected dispatch, got {outcome:?}");
    };

    // Последний openai-codex/* исчезает из каталога до первого захвата: подтверждённая
    // модель всё ещё допустима, но ключ уже получил новое поколение.
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[kimi_model])],
    )
    .await;
    let key = BindingKey::new(machine, "pi", ProviderGroup::Prefix("openai-codex".into()))?;
    let generation_after_removal = binding_generation(&pool, owner, &key).await?;
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await?
        .expect("confirmed unlisted model remains claimable");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, String, i64, String, String, String, String) = sqlx::query_as(
        "select target_kind,subscription,account,binding_generation,group_kind,
                provider_group,sent_model,model_evidence
           from quota_dispatch_assignments where command_id=$1 and dispatch_attempt=1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        assignment,
        (
            "pair".into(),
            "codex".into(),
            "work".into(),
            generation_after_removal,
            "prefix".into(),
            "openai-codex".into(),
            codex_model.into(),
            "confirmed".into(),
        )
    );

    // Учётная запись возвращается A→B→A, пока префикс так и не появился в каталоге:
    // поколение обязано вырасти, иначе замороженная привязка снова совпала бы.
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "other", &[kimi_model])],
    )
    .await;
    let generation_other = binding_generation(&pool, owner, &key).await?;
    assert!(
        generation_other > generation_after_removal,
        "unlisted extant prefix must bump on account change"
    );
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[kimi_model])],
    )
    .await;
    let generation_work = binding_generation(&pool, owner, &key).await?;
    assert!(
        generation_work > generation_other,
        "unlisted extant prefix must bump on account return"
    );
    assert_eq!(
        binding_generation(&pool, owner, &control_key).await?,
        control_generation,
        "other machine key is untouched"
    );
    let unrelated = BindingKey::new(machine, "pi", ProviderGroup::Prefix("openai".into()))?;
    assert_eq!(
        binding_generation(&pool, owner, &unrelated).await?,
        0,
        "prefix never present must not be backfilled"
    );
    let unchanged = vec![harness("pi", "pi", "work", &[kimi_model])];
    let released = report_released(&pool, owner, machine, unchanged.clone()).await;
    assert!(
        released.is_empty(),
        "identical report changed queues: {released:?}"
    );
    assert_eq!(
        binding_generation(&pool, owner, &key).await?,
        generation_work,
        "identical report must not bump generation"
    );

    // Исчезновение и возврат харнесса тоже поднимают поколение существующего ключа.
    report(&pool, owner, machine, vec![]).await;
    let generation_absent = binding_generation(&pool, owner, &key).await?;
    assert!(
        generation_absent > generation_work,
        "disappearing harness must bump extant unlisted key"
    );
    report(&pool, owner, machine, unchanged).await;
    let generation_returned = binding_generation(&pool, owner, &key).await?;
    assert!(
        generation_returned > generation_absent,
        "reappearing harness must bump extant unlisted key"
    );
    assert_eq!(
        binding_generation(&pool, owner, &control_key).await?,
        control_generation,
        "other machine key stays untouched through harness ABA"
    );

    // Поздний SJ факт с прежней печатью подтверждается журналом, но не даёт эффектов.
    let reset = persisted_owner_time(&pool, owner).await? + Duration::hours(2);
    let before_holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    let before_inputs: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    let before_limits: Option<i32> = sqlx::query_scalar(
        "select five_hour_used_permille from provider_limits where provider='codex' and account='work'",
    )
    .fetch_optional(&pool)
    .await?
    .flatten();
    let late_batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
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
        ],
    };
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &late_batch,
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 },
        "stale late fact must still be acknowledged in the journal"
    );
    let after_holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        after_holds.0, before_holds.0,
        "stale fact must not add holds"
    );
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes, 0, "stale fact must not open an episode");
    let wakes: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wakes, 0, "stale fact must not schedule a wake");
    let inputs_after: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        inputs_after, before_inputs,
        "stale fact must not add a resume"
    );
    let resume_pending: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(!resume_pending, "stale fact must not mark resume intent");
    let snapshots: i64 = sqlx::query_scalar("select count(*) from limit_snapshots")
        .fetch_one(&pool)
        .await?;
    assert_eq!(snapshots, 0, "stale fact must not write numeric usage");
    let limit_events: i64 = sqlx::query_scalar(
        "select count(*) from events where kind='limit_reached' and conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(limit_events, 0, "stale fact must not emit a limit event");
    let free: i64 = sqlx::query_scalar("select count(*) from free_tier_exhaustions")
        .fetch_one(&pool)
        .await?;
    assert_eq!(free, 0, "stale fact must not record a free-tier stop");
    let after_limits: Option<i32> = sqlx::query_scalar(
        "select five_hour_used_permille from provider_limits where provider='codex' and account='work'",
    )
    .fetch_optional(&pool)
    .await?
    .flatten();
    assert_eq!(
        after_limits, before_limits,
        "stale fact must not write numeric limits"
    );
    let assignment_after: (String, String, String, i64, String, String, String, String) =
        sqlx::query_as(
            "select target_kind,subscription,account,binding_generation,group_kind,
                provider_group,sent_model,model_evidence
           from quota_dispatch_assignments where command_id=$1 and dispatch_attempt=1",
        )
        .bind(command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        assignment_after, assignment,
        "prior assignment must stay intact"
    );

    // Новая законная выдача после возврата метки получает текущее поколение и работает.
    let (fresh_conv, fresh_exec) =
        live_conversation(&pool, owner, machine, "pi", codex_model).await;
    let _fresh_input = submit_for(&pool, owner, fresh_conv).await;
    let outcome = dispatch_next(&pool, fresh_conv, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: fresh_command,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected fresh dispatch, got {outcome:?}");
    };
    let fresh_claim = outbox::claim_for_send(&pool, &command_row(&pool, fresh_command).await)
        .await?
        .expect("fresh confirmed model admitted");
    assert!(fresh_claim.newly_claimed);
    let fresh_generation: i64 = sqlx::query_scalar(
        "select binding_generation from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=1",
    )
    .bind(fresh_command)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        fresh_generation, generation_returned,
        "new legitimate assignment must bind current generation"
    );
    let fresh_batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: fresh_exec.execution_id.to_string(),
                        generation: fresh_exec.generation as u64,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::LimitReached(LimitReached {
                        execution_id: fresh_exec.execution_id.to_string(),
                        provider: "pi".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: reset.timestamp_millis() as u64,
                        input_command_id: fresh_command.to_string(),
                        account: "work".into(),
                        model: String::new(),
                    })),
                }),
            },
        ],
    };
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine,
                &seed.credential_digest(),
                JournalKind::Sj,
                &fresh_batch,
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let fresh_holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(fresh_conv)
            .fetch_one(&pool)
            .await?;
    assert!(
        fresh_holds.0.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                ..
            } if provider == "codex" && account == "work" && window == "five_hour"
        )),
        "fresh timestamped fact must create the pair hold: {:?}",
        fresh_holds.0
    );
    let active_episode: String = sqlx::query_scalar(
        "select subscription from quota_episodes
          where owner_id=$1 and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active_episode, "codex");
    let fresh_wake: (String, String) = sqlx::query_as(
        "select payload->>'provider', payload->>'account' from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(fresh_conv)
    .fetch_one(&pool)
    .await?;
    assert_eq!(fresh_wake, ("codex".into(), "work".into()));

    // Подтверждённая модель и неизменяемое назначение без строки поколения:
    // смена метки всё равно поднимает ключ, а старая печать отклоняется.
    let seed_no_gen = testkit::seed(&pool).await;
    let owner_no_gen = seed_no_gen.owner_id;
    let machine_no_gen = seed_no_gen.machine_id;
    report(
        &pool,
        owner_no_gen,
        machine_no_gen,
        vec![harness("pi", "pi", "work", &[kimi_model])],
    )
    .await;
    let no_gen_key = BindingKey::new(
        machine_no_gen,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    assert_eq!(
        binding_generation(&pool, owner_no_gen, &no_gen_key).await?,
        0,
        "unlisted prefix starts without a generation row"
    );
    let (no_gen_conv, no_gen_exec) =
        live_conversation(&pool, owner_no_gen, machine_no_gen, "pi", codex_model).await;
    let _no_gen_input = submit_for(&pool, owner_no_gen, no_gen_conv).await;
    let outcome = dispatch_next(&pool, no_gen_conv, gate(), Uuid::now_v7()).await?;
    let DispatchOutcome::Dispatched {
        command_id: no_gen_command,
        attempt: 1,
        ..
    } = outcome
    else {
        panic!("expected dispatch without listed prefix, got {outcome:?}");
    };
    let no_gen_claim = outbox::claim_for_send(&pool, &command_row(&pool, no_gen_command).await)
        .await?
        .expect("confirmed unlisted model is claimable without catalog entry");
    assert!(no_gen_claim.newly_claimed);
    let no_gen_assignment: i64 = sqlx::query_scalar(
        "select binding_generation from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=1",
    )
    .bind(no_gen_command)
    .fetch_one(&pool)
    .await?;
    assert_eq!(no_gen_assignment, 0);
    report(
        &pool,
        owner_no_gen,
        machine_no_gen,
        vec![harness("pi", "pi", "other", &[kimi_model])],
    )
    .await;
    let no_gen_other = binding_generation(&pool, owner_no_gen, &no_gen_key).await?;
    assert!(
        no_gen_other > 0,
        "confirmed conversation and durable assignment must bump extant key"
    );
    report(
        &pool,
        owner_no_gen,
        machine_no_gen,
        vec![harness("pi", "pi", "work", &[kimi_model])],
    )
    .await;
    let no_gen_returned = binding_generation(&pool, owner_no_gen, &no_gen_key).await?;
    assert!(no_gen_returned > no_gen_other);
    let no_gen_batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: no_gen_exec.execution_id.to_string(),
                        generation: no_gen_exec.generation as u64,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::LimitReached(LimitReached {
                        execution_id: no_gen_exec.execution_id.to_string(),
                        provider: "pi".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: reset.timestamp_millis() as u64,
                        input_command_id: no_gen_command.to_string(),
                        account: "work".into(),
                        model: String::new(),
                    })),
                }),
            },
        ],
    };
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine_no_gen,
                &seed_no_gen.credential_digest(),
                JournalKind::Sj,
                &no_gen_batch,
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let no_gen_episodes: i64 =
        sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
            .bind(owner_no_gen)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        no_gen_episodes, 0,
        "late fact from pre-ABA assignment must stay stale"
    );
    let no_gen_holds: Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(no_gen_conv)
            .fetch_one(&pool)
            .await?;
    assert!(
        !no_gen_holds.0.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted { .. } | HoldReason::WeeklyReserve { .. }
        )),
        "stale late fact must not add quota holds: {:?}",
        no_gen_holds.0
    );
    Ok(())
}

async fn legacy_model_less_native_overlap_suppresses_exact_and_keeps_tokens(
    pool: PgPool,
) -> TestResult {
    let codex_model = "openai-codex/gpt-6.1-sol";
    let api_model = "openai/gpt-api";

    // Старый нативный Codex/work без модели и печати пересекается и с нативным
    // Codex/work, и с Pi→Codex/work; старт раньше, финиш позже.
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "runs-legacy-a").await;
    report(
        &pool,
        owner,
        machine,
        vec![
            harness("pi", "pi", "work", &[codex_model, api_model]),
            harness("codex", "codex", "work", &["gpt-6.1"]),
            harness("synthetic", "claude", "owner", &["synthetic-small"]),
        ],
    )
    .await;
    let (legacy_conv, legacy_exec, legacy_cmd) =
        live_claimed_command(&pool, owner, machine, "codex", "").await;
    let legacy_assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(legacy_cmd)
            .fetch_one(&pool)
            .await?;
    assert_eq!(legacy_assignments, 0, "model-less legacy run has no stamp");
    let (native_conv, native_exec, native_cmd) =
        live_claimed_command(&pool, owner, machine, "codex", "gpt-6.1").await;
    let (pi_conv, pi_exec, pi_cmd) =
        live_claimed_command(&pool, owner, machine, "pi", codex_model).await;
    let (outside_conv, outside_exec, outside_cmd) =
        live_claimed_command(&pool, owner, machine, "pi", api_model).await;
    let (claude_conv, claude_exec, claude_cmd) =
        live_claimed_command(&pool, owner, machine, "synthetic", "synthetic-small").await;
    let base = synthetic_time(0);
    let reset = base + Duration::days(3);
    set_weekly_reading(&pool, "codex", "work", 701, reset, base).await;
    start_run(&pool, legacy_cmd, legacy_exec, legacy_conv, machine, base).await?;
    start_run(
        &pool,
        native_cmd,
        native_exec,
        native_conv,
        machine,
        base + Duration::seconds(1),
    )
    .await?;
    start_run(
        &pool,
        pi_cmd,
        pi_exec,
        pi_conv,
        machine,
        base + Duration::seconds(2),
    )
    .await?;
    start_run(
        &pool,
        outside_cmd,
        outside_exec,
        outside_conv,
        machine,
        base + Duration::seconds(3),
    )
    .await?;
    start_run(
        &pool,
        claude_cmd,
        claude_exec,
        claude_conv,
        machine,
        base + Duration::seconds(4),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "codex",
        "work",
        703,
        reset,
        base + Duration::seconds(5),
    )
    .await;

    // Завершение старого хода блокирует пересекающиеся Codex-ходы, но не чужой
    // API/Claude и не вне подписки.
    let mut tx = pool.begin().await?;
    let legacy_finish = RunFinished {
        execution_id: legacy_exec.to_string(),
        input_command_id: legacy_cmd.to_string(),
        duration_ms: 9000,
        ..Default::default()
    };
    runs::finish_in_tx(
        &mut tx,
        &legacy_finish,
        &execution_ref(legacy_exec, legacy_conv, machine),
        base + Duration::seconds(9),
        base + Duration::seconds(9),
        &canterlot_hub::pricing::PriceBook::default(),
    )
    .await?;
    let mut observer = pool.acquire().await?;
    for (command, label) in [
        (native_cmd, "stamped native Codex run must be locked"),
        (pi_cmd, "Pi→Codex run must be locked"),
    ] {
        let locked = sqlx::query_scalar::<_, Uuid>(
            "select input_command_id from runs where input_command_id=$1 for update nowait",
        )
        .bind(command)
        .fetch_optional(&mut *observer)
        .await;
        match locked {
            Err(sqlx::Error::Database(db)) => {
                assert_eq!(db.code().as_deref(), Some("55P03"), "{label}");
            }
            other => panic!("{label}: got {other:?}"),
        }
    }
    for command in [outside_cmd, claude_cmd] {
        let free: Option<Uuid> = sqlx::query_scalar(
            "select input_command_id from runs where input_command_id=$1 for update nowait",
        )
        .bind(command)
        .fetch_optional(&mut *observer)
        .await?;
        assert_eq!(free, Some(command), "unrelated run must stay unlocked");
    }
    drop(observer);
    tx.rollback().await?;

    finish_run(
        &pool,
        pi_cmd,
        execution_ref(pi_exec, pi_conv, machine),
        base + Duration::seconds(6),
        4000,
        codex_model,
    )
    .await?;
    finish_run(
        &pool,
        native_cmd,
        execution_ref(native_exec, native_conv, machine),
        base + Duration::seconds(7),
        6000,
        "gpt-6.1",
    )
    .await?;
    finish_run(
        &pool,
        outside_cmd,
        execution_ref(outside_exec, outside_conv, machine),
        base + Duration::seconds(8),
        5000,
        api_model,
    )
    .await?;
    finish_run(
        &pool,
        legacy_cmd,
        execution_ref(legacy_exec, legacy_conv, machine),
        base + Duration::seconds(9),
        9000,
        "gpt-6.1",
    )
    .await?;
    finish_run(
        &pool,
        claude_cmd,
        execution_ref(claude_exec, claude_conv, machine),
        base + Duration::seconds(10),
        6000,
        "synthetic-small",
    )
    .await?;
    assert_eq!(
        run_samples(&pool, legacy_cmd).await?,
        (Some(701), Some(703), true, true),
        "model-less native run still samples but is marked overlapped"
    );
    assert_eq!(
        run_samples(&pool, native_cmd).await?,
        (Some(701), Some(703), true, true)
    );
    assert_eq!(
        run_samples(&pool, pi_cmd).await?,
        (None, None, true, true),
        "Pi run overlaps through its effective pair without physical samples"
    );
    assert_eq!(
        run_samples(&pool, outside_cmd).await?,
        (None, None, false, true),
        "outside API run stays independent"
    );
    assert_eq!(
        run_samples(&pool, claude_cmd).await?,
        (None, None, false, true)
    );
    let mut conn = pool.acquire().await?;
    for (conversation, command) in [(legacy_conv, legacy_cmd), (native_conv, native_cmd)] {
        let costs = history::run_costs(&mut conn, conversation, &[command]).await?;
        let limit = costs[0].limit.as_ref().expect("Codex weekly limit");
        assert_eq!(limit.weekly_delta_permille, 2);
        assert!(
            !limit.exact,
            "shared delta must not stay exact for {conversation}"
        );
    }
    let pi_costs = history::run_costs(&mut conn, pi_conv, &[pi_cmd]).await?;
    assert!(pi_costs[0].limit.is_none());
    let outside_costs = history::run_costs(&mut conn, outside_conv, &[outside_cmd]).await?;
    assert!(outside_costs[0].limit.is_none());
    let rows = limits::usage_by_day(
        &pool,
        owner,
        None,
        base - Duration::minutes(1),
        base + Duration::minutes(1),
        "UTC",
    )
    .await?;
    assert_eq!(rows.len(), 5);
    for (conversation, provider, account, model) in [
        (legacy_conv, "codex", "work", "gpt-6.1"),
        (native_conv, "codex", "work", "gpt-6.1"),
        (pi_conv, "pi", "work", codex_model),
        (outside_conv, "pi", "work", api_model),
        (claude_conv, "claude", "owner", "synthetic-small"),
    ] {
        let row = rows
            .iter()
            .find(|row| row.conversation_id == conversation)
            .expect("usage row");
        assert_eq!(row.provider, provider);
        assert_eq!(row.account, account);
        assert_eq!(row.model, model);
        assert_eq!((row.input_tokens, row.output_tokens), (10, 20));
        assert_eq!(row.weekly_delta_permille, 0);
    }
    assert_eq!(rows.iter().map(|row| row.input_tokens).sum::<i64>(), 50);
    assert_eq!(rows.iter().map(|row| row.output_tokens).sum::<i64>(), 100);

    // Обратный порядок старта/финиша: печать начинает ход, старый ход заканчивается
    // первым, а позднее завершение печати пересчитывает пересечение с закрытым старым.
    let owner_b = new_owner(&pool).await;
    let machine_b = new_machine(&pool, owner_b, "runs-legacy-b").await;
    report(
        &pool,
        owner_b,
        machine_b,
        vec![
            harness("pi", "pi", "workb", &[codex_model]),
            harness("codex", "codex", "workb", &["gpt-6.1"]),
        ],
    )
    .await;
    let (legacy_conv_b, legacy_exec_b, legacy_cmd_b) =
        live_claimed_command(&pool, owner_b, machine_b, "codex", "").await;
    let (native_conv_b, native_exec_b, native_cmd_b) =
        live_claimed_command(&pool, owner_b, machine_b, "codex", "gpt-6.1").await;
    let (pi_conv_b, pi_exec_b, pi_cmd_b) =
        live_claimed_command(&pool, owner_b, machine_b, "pi", codex_model).await;
    let base_b = synthetic_time(3600);
    let reset_b = base_b + Duration::days(3);
    set_weekly_reading(&pool, "codex", "workb", 701, reset_b, base_b).await;
    start_run(
        &pool,
        native_cmd_b,
        native_exec_b,
        native_conv_b,
        machine_b,
        base_b,
    )
    .await?;
    start_run(
        &pool,
        pi_cmd_b,
        pi_exec_b,
        pi_conv_b,
        machine_b,
        base_b + Duration::seconds(1),
    )
    .await?;
    start_run(
        &pool,
        legacy_cmd_b,
        legacy_exec_b,
        legacy_conv_b,
        machine_b,
        base_b + Duration::seconds(2),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "codex",
        "workb",
        703,
        reset_b,
        base_b + Duration::seconds(3),
    )
    .await;
    finish_run(
        &pool,
        legacy_cmd_b,
        execution_ref(legacy_exec_b, legacy_conv_b, machine_b),
        base_b + Duration::seconds(4),
        2000,
        "gpt-6.1",
    )
    .await?;
    finish_run(
        &pool,
        native_cmd_b,
        execution_ref(native_exec_b, native_conv_b, machine_b),
        base_b + Duration::seconds(5),
        5000,
        "gpt-6.1",
    )
    .await?;
    finish_run(
        &pool,
        pi_cmd_b,
        execution_ref(pi_exec_b, pi_conv_b, machine_b),
        base_b + Duration::seconds(6),
        5000,
        codex_model,
    )
    .await?;
    assert_eq!(
        run_samples(&pool, legacy_cmd_b).await?,
        (Some(701), Some(703), true, true)
    );
    assert_eq!(
        run_samples(&pool, native_cmd_b).await?,
        (Some(701), Some(703), true, true),
        "late stamped finish keeps recalculation"
    );
    assert_eq!(
        run_samples(&pool, pi_cmd_b).await?,
        (None, None, true, true)
    );
    let mut conn = pool.acquire().await?;
    for (conversation, command) in [(legacy_conv_b, legacy_cmd_b), (native_conv_b, native_cmd_b)] {
        let costs = history::run_costs(&mut conn, conversation, &[command]).await?;
        let limit = costs[0].limit.as_ref().expect("Codex weekly limit");
        assert_eq!(limit.weekly_delta_permille, 2);
        assert!(!limit.exact);
    }

    // Другая учётная запись того же провайдера не пересекается и сохраняет точность.
    let owner_c = new_owner(&pool).await;
    let machine_work = new_machine(&pool, owner_c, "runs-sep-work").await;
    let machine_other = new_machine(&pool, owner_c, "runs-sep-other").await;
    report(
        &pool,
        owner_c,
        machine_work,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    report(
        &pool,
        owner_c,
        machine_other,
        vec![harness("codex", "codex", "other", &["gpt-6.1"])],
    )
    .await;
    let (stamped_conv, stamped_exec, stamped_cmd) =
        live_claimed_command(&pool, owner_c, machine_work, "codex", "gpt-6.1").await;
    let (other_conv, other_exec, other_cmd) =
        live_claimed_command(&pool, owner_c, machine_other, "codex", "").await;
    let base_c = synthetic_time(7200);
    let reset_c = base_c + Duration::days(3);
    set_weekly_reading(&pool, "codex", "work", 701, reset_c, base_c).await;
    set_weekly_reading(&pool, "codex", "other", 701, reset_c, base_c).await;
    start_run(
        &pool,
        stamped_cmd,
        stamped_exec,
        stamped_conv,
        machine_work,
        base_c,
    )
    .await?;
    start_run(
        &pool,
        other_cmd,
        other_exec,
        other_conv,
        machine_other,
        base_c + Duration::seconds(1),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "codex",
        "work",
        703,
        reset_c,
        base_c + Duration::seconds(2),
    )
    .await;
    set_weekly_reading(
        &pool,
        "codex",
        "other",
        703,
        reset_c,
        base_c + Duration::seconds(2),
    )
    .await;
    finish_run(
        &pool,
        other_cmd,
        execution_ref(other_exec, other_conv, machine_other),
        base_c + Duration::seconds(3),
        2000,
        "gpt-6.1",
    )
    .await?;
    finish_run(
        &pool,
        stamped_cmd,
        execution_ref(stamped_exec, stamped_conv, machine_work),
        base_c + Duration::seconds(4),
        4000,
        "gpt-6.1",
    )
    .await?;
    assert_eq!(
        run_samples(&pool, other_cmd).await?,
        (Some(701), Some(703), false, true),
        "separate account must not overlap"
    );
    assert_eq!(
        run_samples(&pool, stamped_cmd).await?,
        (Some(701), Some(703), false, true)
    );
    let mut conn = pool.acquire().await?;
    for (conversation, command) in [(other_conv, other_cmd), (stamped_conv, stamped_cmd)] {
        let costs = history::run_costs(&mut conn, conversation, &[command]).await?;
        let limit = costs[0].limit.as_ref().expect("Codex weekly limit");
        assert_eq!(limit.weekly_delta_permille, 2);
        assert!(limit.exact);
    }

    // Ручная привязка Pi к codex/manual остаётся действительной и связывается со
    // старым model-less Codex на удалённой машине той же пары.
    let owner_d = new_owner(&pool).await;
    let machine_pi = new_machine(&pool, owner_d, "runs-manual-pi").await;
    let machine_codex = new_machine(&pool, owner_d, "runs-manual-codex").await;
    report(
        &pool,
        owner_d,
        machine_pi,
        vec![harness("pi", "pi", "work", &[codex_model])],
    )
    .await;
    report(
        &pool,
        owner_d,
        machine_codex,
        vec![harness("codex", "codex", "manual", &["gpt-6.1"])],
    )
    .await;
    let manual_key = BindingKey::new(
        machine_pi,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )?;
    let manual_target = BindingTarget::Pair(QuotaPair::new("codex", "manual")?);
    let mut tx = pool.begin().await?;
    set_override_in_tx(&mut tx, owner_d, &manual_key, &manual_target, 0).await?;
    tx.commit().await?;
    let (manual_conv, manual_exec, manual_cmd) =
        live_claimed_command(&pool, owner_d, machine_pi, "pi", codex_model).await;
    let manual_assignment: (String, String) = sqlx::query_as(
        "select target_kind,account from quota_dispatch_assignments where command_id=$1",
    )
    .bind(manual_cmd)
    .fetch_one(&pool)
    .await?;
    assert_eq!(manual_assignment, ("pair".into(), "manual".into()));
    let (remote_conv, remote_exec, remote_cmd) =
        live_claimed_command(&pool, owner_d, machine_codex, "codex", "").await;
    let base_d = synthetic_time(10800);
    let reset_d = base_d + Duration::days(3);
    set_weekly_reading(&pool, "codex", "manual", 701, reset_d, base_d).await;
    start_run(
        &pool,
        manual_cmd,
        manual_exec,
        manual_conv,
        machine_pi,
        base_d,
    )
    .await?;
    start_run(
        &pool,
        remote_cmd,
        remote_exec,
        remote_conv,
        machine_codex,
        base_d + Duration::seconds(1),
    )
    .await?;
    set_weekly_reading(
        &pool,
        "codex",
        "manual",
        703,
        reset_d,
        base_d + Duration::seconds(2),
    )
    .await;
    finish_run(
        &pool,
        manual_cmd,
        execution_ref(manual_exec, manual_conv, machine_pi),
        base_d + Duration::seconds(3),
        3000,
        codex_model,
    )
    .await?;
    finish_run(
        &pool,
        remote_cmd,
        execution_ref(remote_exec, remote_conv, machine_codex),
        base_d + Duration::seconds(4),
        3000,
        "gpt-6.1",
    )
    .await?;
    assert_eq!(
        run_samples(&pool, manual_cmd).await?,
        (None, None, true, true)
    );
    assert_eq!(
        run_samples(&pool, remote_cmd).await?,
        (Some(701), Some(703), true, true),
        "manual target pair overlaps legacy native run"
    );
    let mut conn = pool.acquire().await?;
    let remote_costs = history::run_costs(&mut conn, remote_conv, &[remote_cmd]).await?;
    let remote_limit = remote_costs[0].limit.as_ref().expect("Codex weekly limit");
    assert_eq!(remote_limit.weekly_delta_permille, 2);
    assert!(!remote_limit.exact);
    Ok(())
}

/// Обычный отчёт и правка только списка моделей не должны обращаться к таблице
/// неизменяемых назначений: без неё отчёт обязан пройти, а список моделей — поднять
/// перечисленный ключ.
#[tokio::test]
async fn machine_report_skips_extant_assignment_scan_without_catalog_transitions() -> TestResult {
    let pool = testkit::db().await;
    let owner = new_owner(&pool).await;
    let machine = new_machine(&pool, owner, "report-no-extant-scan").await;
    let codex_model = "openai-codex/gpt-6.1-sol";
    let kimi_model = "kimi-coding/k3";
    report(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model, kimi_model])],
    )
    .await;
    let kimi_key = BindingKey::new(machine, "pi", ProviderGroup::Prefix("kimi-coding".into()))?;
    let before = binding_generation(&pool, owner, &kimi_key).await?;
    sqlx::query(
        "alter table quota_dispatch_assignments
           rename to quota_dispatch_assignments_no_scan",
    )
    .execute(&pool)
    .await?;
    let released = report_released(
        &pool,
        owner,
        machine,
        vec![harness("pi", "pi", "work", &[codex_model, kimi_model])],
    )
    .await;
    assert!(
        released.is_empty(),
        "identical report changed queues: {released:?}"
    );
    let released = report_released(
        &pool,
        owner,
        machine,
        vec![harness(
            "pi",
            "pi",
            "work",
            &[codex_model, kimi_model, "kimi-coding/k4"],
        )],
    )
    .await;
    assert!(
        released.is_empty(),
        "model-list-only report changed queues: {released:?}"
    );
    assert!(
        binding_generation(&pool, owner, &kimi_key).await? > before,
        "listed prefix must still bump on a model-list-only change"
    );
    sqlx::query(
        "alter table quota_dispatch_assignments_no_scan
           rename to quota_dispatch_assignments",
    )
    .execute(&pool)
    .await?;
    Ok(())
}

async fn machine_report_state(pool: &PgPool, owner: Uuid, machine: Uuid) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object(
           'machine', (select jsonb_build_object(
              'worker_version', m.worker_version,
              'allowed_roots', m.allowed_roots,
              'capabilities', m.capabilities,
              'containment', m.containment,
              'os', m.os,
              'reported_at', m.reported_at,
              'limits_ok', m.limits_ok,
              'home_dir', m.home_dir,
              'worktree_root', m.worktree_root,
              'memory_work_roots', m.memory_work_roots,
              'jobs_max_running', m.jobs_max_running
            ) from machines m where m.id=$1 and m.owner_id=$2),
           'harnesses', (select coalesce(jsonb_agg(to_jsonb(h) order by h.harness), '[]'::jsonb)
              from machine_harnesses h where h.machine_id=$1),
           'catalog_state', (select coalesce(jsonb_agg(to_jsonb(c) order by c.machine_id), '[]'::jsonb)
              from machine_catalog_state c where c.machine_id=$1),
           'opencode_catalog', (select coalesce(jsonb_agg(to_jsonb(o) order by o.machine_id), '[]'::jsonb)
              from machine_opencode_catalog o where o.machine_id=$1),
           'go_catalog_generations', (select coalesce(jsonb_agg(to_jsonb(g) order by g.harness,g.account), '[]'::jsonb)
              from go_catalog_generations g where g.machine_id=$1),
           'go_account_revisions', (select coalesce(jsonb_agg(to_jsonb(r) order by r.account), '[]'::jsonb)
              from go_account_revisions r where r.machine_id=$1),
           'quota_generations', (select coalesce(jsonb_agg(to_jsonb(q) order by q.harness,q.group_kind,q.provider_group), '[]'::jsonb)
              from quota_binding_generations q where q.owner_id=$2 and q.machine_id=$1),
           'updates', (select count(*) from machine_updates u where u.machine_id=$1),
           'events', (select count(*) from events e
              where e.kind='machine_report_updated'
                and e.payload->>'machine_id'=$1::text)
         )",
    )
    .bind(machine)
    .bind(owner)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn machine_report_rejects_duplicate_harnesses_without_changes() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let build = |version: &str, harnesses: Vec<HarnessInfo>| MachineReport {
        worker_version: version.into(),
        allowed_roots: vec!["/tmp".into()],
        containment: "process_group".into(),
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses,
        ..Default::default()
    };
    let opencode = harness(
        "opencode",
        "opencode",
        "usage-main",
        &["opencode-go/deepseek-v4.1-flash"],
    );
    let codex = harness("codex", "codex", "work", &["gpt-6.1-sol"]);
    let good = build("good-1", vec![opencode.clone(), codex.clone()]);
    machine_info::apply_report(&pool, owner, machine, &good, Uuid::now_v7())
        .await
        .expect("first good report");
    machine_info::apply_report(&pool, owner, machine, &good, Uuid::now_v7())
        .await
        .expect("second identical good report");
    let before = machine_report_state(&pool, owner, machine).await;

    for (label, duplicate) in [
        (
            "identical",
            build("bad-identical", vec![opencode.clone(), opencode.clone()]),
        ),
        (
            "conflicting",
            build(
                "bad-conflicting",
                vec![
                    harness(
                        "opencode",
                        "opencode",
                        "usage-main",
                        &["opencode-go/deepseek-v4.1-flash"],
                    ),
                    harness(
                        "opencode",
                        "opencode",
                        "other-account",
                        &["opencode-go/other-model"],
                    ),
                ],
            ),
        ),
        (
            "normalized",
            build(
                "bad-normalized",
                vec![
                    harness(
                        "opencode\u{fffd}",
                        "opencode",
                        "usage-main",
                        &["opencode-go/deepseek-v4.1-flash"],
                    ),
                    harness(
                        "opencode\0",
                        "opencode",
                        "usage-main",
                        &["opencode-go/deepseek-v4.1-flash"],
                    ),
                ],
            ),
        ),
    ] {
        let error = machine_info::apply_report(&pool, owner, machine, &duplicate, Uuid::now_v7())
            .await
            .expect_err(label);
        let _ = error;
        assert_eq!(
            machine_report_state(&pool, owner, machine).await,
            before,
            "{label}: duplicate report partially changed the machine"
        );
    }

    let final_report = build("good-2", vec![opencode]);
    machine_info::apply_report(&pool, owner, machine, &final_report, Uuid::now_v7())
        .await
        .expect("valid report after duplicate rejection");
    let after = machine_report_state(&pool, owner, machine).await;
    assert_eq!(after["machine"]["worker_version"], json!("good-2"));
    let harness_names: Vec<&str> = after["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["harness"].as_str())
        .collect();
    assert_eq!(harness_names, vec!["opencode"]);
}

/// Настоящие случаи на шаблоне базы хаба с откатом снимка перед каждым.
#[tokio::test]
async fn quota_foundation_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        snapshot_resolves_actual_catalog_and_two_labels,
        remote_pi_and_local_conflict,
        reset_recreate_no_observation_and_stale_revision,
        manual_conflict_and_validation,
        conservative_old_data,
        immutable_assignment_retry_replay_and_missing_attempt,
        stale_grants_and_episode_rollover,
        wake_recheck_survives_reset_until_rollover,
        snapshot_reads_are_coherent_and_guarded,
        override_write_rolls_back_in_transaction,
        claim_revalidates_unlisted_pending_model_and_preserves_legacy,
        released_proven_unsent_assignment_conflict_requeues_new_attempt,
        sj_foreign_second_record_does_not_roll_episode_or_timer,
        pi_text_stop_preserves_timed_shared_episode_without_numeric_usage,
        mixed_stamped_and_unstamped_attempts_do_not_lie_about_late_fact,
        shared_assignment_overlap_suppresses_exact_weekly_delta_without_changing_tokens,
        blocked_preclaim_retry_is_attributed_to_real_retry_fact,
        released_stamped_command_legacy_retry_never_uses_old_stamp,
        overlap_locks_only_relevant_runs,
        opencode_go_and_outside_attribute_weekly_samples_by_assignment,
        filtered_pi_prefix_aba_rejects_late_stamped_fact,
        legacy_model_less_native_overlap_suppresses_exact_and_keeps_tokens,
    );
}
