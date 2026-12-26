//! Регрессии сохранения общего эпизода, привязки проверенного пробуждения к
//! намерению продолжить и порядка замков через FK перепроверки на эпизод.

use super::*;
use crate::support::locks::{pid, waiting_behind};
use canterlot_hub::{
    ingest::{IngestOutcome, JournalKind},
    machine_info,
    model::ExecutionState,
    outbox,
};
use canterlot_proto::worker::v1::{
    HarnessInfo, JournalOpened, JournalRecord, JournalRecords, MachineReport, ModelInfo, RecordBody,
};

const CODEX_MODEL: &str = "openai-codex/gpt-6.1-sol";
const CODEX_MODEL_ALT: &str = "openai-codex/gpt-6.2-sol";
const OUTSIDE_MODEL: &str = "openai/gpt";
const OPENCODE_GO_MODEL: &str = "opencode-go/deepseek-v4.1-flash";
const OPENCODE_API_MODEL: &str = "openai/gpt-6.1-sol";

// Детерминированное время сценариев вместо чтения системных часов.
fn fixed_now() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(1_800_000_000_000).unwrap()
}

fn harness_info(name: &str, provider: &str, account: &str, models: &[&str]) -> HarnessInfo {
    HarnessInfo {
        harness: name.into(),
        provider: provider.into(),
        title: name.into(),
        account: account.into(),
        models: models
            .iter()
            .map(|id| ModelInfo {
                id: (*id).into(),
                title: (*id).into(),
                efforts: vec!["low".into(), "high".into()],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn report_harnesses(pool: &PgPool, owner: Uuid, machine: Uuid, harnesses: Vec<HarnessInfo>) {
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

async fn live_conversation(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    model: &str,
    crunch: bool,
) -> (Uuid, executions::StartedExecution) {
    let conversation = testkit::seed_conversation(pool, owner, machine).await;
    sqlx::query(
        "update conversations
            set harness=$2, model=$3, effort='low', crunch_enabled=$4
          where id=$1",
    )
    .bind(conversation)
    .bind(harness)
    .bind(model)
    .bind(crunch)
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
    sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
        .bind(conversation)
        .execute(pool)
        .await
        .unwrap();
    (conversation, started)
}

async fn submit_and_claim(pool: &PgPool, owner: Uuid, conversation: Uuid) -> Uuid {
    submit_input(
        pool,
        SubmitInput {
            owner_id: owner,
            conversation_id: conversation,
            idempotency_key: Uuid::now_v7().to_string(),
            content: text("input"),
            received_at: fixed_now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    let outcome = dispatch_next(
        pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "instructions_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let DispatchOutcome::Dispatched { command_id, .. } = outcome else {
        panic!("expected dispatch, got {outcome:?}");
    };
    let row: outbox::CommandRow = sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let claim = outbox::claim_for_send(pool, &row)
        .await
        .unwrap()
        .expect("claim");
    assert!(claim.newly_claimed);
    command_id
}

async fn send_limit_fact(
    pool: &PgPool,
    seed: &testkit::Seed,
    execution: &executions::StartedExecution,
    provider: &str,
    account: &str,
    command: Uuid,
    resets_at: Option<DateTime<Utc>>,
) {
    let batch = JournalRecords {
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
                        provider: provider.into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: resets_at.map_or(0, |at| at.timestamp_millis() as u64),
                        input_command_id: command.to_string(),
                        account: account.into(),
                        model: String::new(),
                    })),
                }),
            },
        ],
    };
    let outcome = Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch,
        )
        .await
        .unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 2 });
}

struct SharedSetup {
    seed: testkit::Seed,
    t1: DateTime<Utc>,
    pi_conv: Uuid,
    native_conv: Uuid,
    episode_id: Uuid,
    total_episodes: i64,
    wake_id: Uuid,
    wake_run_at: DateTime<Utc>,
    wake_payload: Value,
    native_holds: Vec<HoldReason>,
}

async fn setup_shared_pause_and_timed_sibling(pool: &PgPool, pi_first: bool) -> SharedSetup {
    setup_sibling_pair(pool, pi_first, true).await
}

async fn setup_sibling_pair(pool: &PgPool, pi_first: bool, timed_pi: bool) -> SharedSetup {
    let seed = testkit::seed(pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    report_harnesses(
        pool,
        owner,
        machine,
        vec![
            harness_info(
                "pi",
                "pi",
                "work",
                &[CODEX_MODEL, CODEX_MODEL_ALT, OUTSIDE_MODEL],
            ),
            harness_info("codex", "codex", "work", &["gpt-6.1"]),
        ],
    )
    .await;
    // При приёме журнала хаб сверяет явный срок с реальным временем обработки.
    let now: DateTime<Utc> = sqlx::query_scalar(
        "select date_trunc('milliseconds',created_at) from conversations where id=$1",
    )
    .bind(seed.conversation_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let t1 = now + TimeDelta::hours(2);
    let (native_conv, native_exec) =
        live_conversation(pool, owner, machine, "codex", "gpt-6.1", true).await;
    let native_command = submit_and_claim(pool, owner, native_conv).await;
    let (pi_conv, pi_exec) =
        live_conversation(pool, owner, machine, "pi", CODEX_MODEL, false).await;
    let pi_command = submit_and_claim(pool, owner, pi_conv).await;
    // Срок соседнего чата сам по себе не разрешает одноразовое продолжение Pi.
    let pi_reset = timed_pi.then_some(t1);
    if pi_first {
        send_limit_fact(pool, &seed, &pi_exec, "pi", "work", pi_command, pi_reset).await;
        send_limit_fact(
            pool,
            &seed,
            &native_exec,
            "codex",
            "work",
            native_command,
            Some(t1),
        )
        .await;
    } else {
        send_limit_fact(
            pool,
            &seed,
            &native_exec,
            "codex",
            "work",
            native_command,
            Some(t1),
        )
        .await;
        send_limit_fact(pool, &seed, &pi_exec, "pi", "work", pi_command, pi_reset).await;
    }
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].1, Some(t1));
    let episode_id = active[0].0;
    let total_episodes: i64 =
        sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await
            .unwrap();
    let (wake_id, wake_run_at, wake_payload): (Uuid, DateTime<Utc>, Value) = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(native_conv)
    .fetch_one(pool)
    .await
    .unwrap();
    let native_holds = holds(pool, native_conv).await;
    SharedSetup {
        seed,
        t1,
        pi_conv,
        native_conv,
        episode_id,
        total_episodes,
        wake_id,
        wake_run_at,
        wake_payload,
        native_holds,
    }
}

fn has_work_five_hour(holds: &[HoldReason], wake_at: DateTime<Utc>) -> bool {
    holds.iter().any(|hold| {
        matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                wake_at: at,
                ..
            } if provider == "codex"
                && account == "work"
                && window == "five_hour"
                && at.timestamp_millis() == wake_at.timestamp_millis()
        )
    })
}

async fn arm_preserves_timed_sibling(pool: &PgPool, pi_first: bool) {
    let s = setup_shared_pause_and_timed_sibling(pool, pi_first).await;
    let arm_now = s.t1 - TimeDelta::hours(1);
    let outcome = crunch::resume_at_reset(
        pool,
        s.seed.owner_id,
        s.pi_conv,
        if pi_first {
            "arm-pi-first"
        } else {
            "arm-pi-second"
        },
        &LimitsConfig::default(),
        arm_now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(outcome, crunch::ResumeAtResetOutcome::Armed);
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(s.seed.owner_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        active,
        vec![(s.episode_id, Some(s.t1))],
        "armed Pi hold must keep the timed native episode"
    );
    let total: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(s.seed.owner_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(total, s.total_episodes, "no replacement episode");
    let wake: (String, DateTime<Utc>, Value) =
        sqlx::query_as("select state,run_at,payload from scheduled_jobs where id=$1")
            .bind(s.wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(wake.0, "pending");
    assert_eq!(wake.1, s.wake_run_at);
    assert_eq!(wake.2, s.wake_payload);
    let wake_episode: Uuid =
        sqlx::query_scalar("select episode_id from quota_wake_rechecks where job_id=$1")
            .bind(s.wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(wake_episode, s.episode_id);
    assert_eq!(holds(pool, s.native_conv).await, s.native_holds);
    let pi_holds = holds(pool, s.pi_conv).await;
    assert!(
        has_work_five_hour(&pi_holds, s.t1),
        "the one-shot hold uses the shared reset: {pi_holds:?}"
    );
    let pi_pause: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(s.pi_conv)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        !pi_pause
            .0
            .iter()
            .any(|reason| matches!(reason, PauseReason::LimitReached { .. }))
    );
    let pi_wake: (DateTime<Utc>, Value) = sqlx::query_as(
        "select run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex@work:five_hour'",
    )
    .bind(s.pi_conv)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        pi_wake.0,
        s.t1 + TimeDelta::seconds(20),
        "wake waits for the shared reset plus grace"
    );
    assert_eq!(
        pi_wake.1["resets_at"],
        json!(s.t1.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    );
    assert_eq!(pi_wake.1["one_shot"], json!(true));

    // Старое нативное пробуждение остаётся действующим и по-прежнему требует
    // подтверждения сброса показаниями, а не снимается по часам.
    let patient = LimitsConfig {
        unverified_wake_after: Duration::from_secs(30 * 86_400),
        ..Default::default()
    };
    let mut tx = pool.begin().await.unwrap();
    let late = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: s.wake_id,
            kind: JobKind::Wake,
            owner_id: s.seed.owner_id,
            conversation_id: Some(s.native_conv),
            run_at: s.wake_run_at,
            payload: s.wake_payload,
            attempts: 0,
        },
        &patient,
        s.t1 + TimeDelta::seconds(60),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(late, JobOutcome::Retry { poll: true, .. }),
        "timed wake must still poll for reset proof, got {late:?}"
    );
    assert_eq!(holds(pool, s.native_conv).await, s.native_holds);
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(s.native_conv)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(wake_inputs, 0);
}

#[tokio::test]
async fn one_shot_arm_cannot_borrow_native_reset_for_manual_pi_in_either_order() {
    let pool = canterlot_hub::testkit::db().await;
    for pi_first in [true, false] {
        let s = setup_sibling_pair(&pool, pi_first, false).await;
        let result = crunch::resume_at_reset(
            &pool,
            s.seed.owner_id,
            s.pi_conv,
            "arm-manual",
            &LimitsConfig::default(),
            s.t1 - TimeDelta::hours(1),
            Uuid::now_v7(),
        )
        .await;
        assert!(
            matches!(result, Err(crunch::CrunchError::InvalidState)),
            "{result:?}"
        );
        let intact: bool = sqlx::query_scalar(
            "select exists(select 1 from go_pi_manual_pauses where conversation_id=$1)
             and not exists(select 1 from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending')
             and exists(select 1 from scheduled_jobs where id=$2 and state='pending' and run_at=$3 and payload=$4)
             and exists(select 1 from quota_episodes where id=$5 and state='active' and resets_at=$6)")
             .bind(s.pi_conv).bind(s.wake_id).bind(s.wake_run_at).bind(s.wake_payload)
             .bind(s.episode_id).bind(s.t1).fetch_one(&pool).await.unwrap();
        assert!(intact);
        assert_eq!(holds(&pool, s.native_conv).await, s.native_holds);
    }
}

#[tokio::test]
async fn one_shot_arm_preserves_timed_sibling_episode_and_wake_in_both_orders() {
    let pool = canterlot_hub::testkit::db().await;
    arm_preserves_timed_sibling(&pool, true).await;
    arm_preserves_timed_sibling(&pool, false).await;
}

#[tokio::test]
async fn one_shot_arm_rejects_drifted_pause_without_sibling_effects() {
    let pool = canterlot_hub::testkit::db().await;
    let s = setup_shared_pause_and_timed_sibling(&pool, true).await;
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='codex' and account='work' for update",
    )
    .execute(&mut *blocker)
    .await
    .unwrap();
    let holder = pid(&mut blocker).await;
    let pool_resume = pool.clone();
    let owner = s.seed.owner_id;
    let pi_conv = s.pi_conv;
    let arm_now = s.t1 - TimeDelta::hours(1);
    let task = tokio::spawn(async move {
        crunch::resume_at_reset(
            &pool_resume,
            owner,
            pi_conv,
            "drift",
            &LimitsConfig::default(),
            arm_now,
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(&pool, holder, 1).await;
    let pauses: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(s.pi_conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut pauses = pauses.0;
    let mut changed = false;
    for reason in &mut pauses {
        if let PauseReason::LimitReached { resets_at, .. } = reason {
            *resets_at = Some(s.t1 + TimeDelta::hours(5));
            changed = true;
        }
    }
    assert!(changed);
    sqlx::query("update queue_state set pause_reasons=$2::jsonb where conversation_id=$1")
        .bind(s.pi_conv)
        .bind(serde_json::to_value(&pauses).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    blocker.rollback().await.unwrap();
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(crunch::CrunchError::InvalidState)),
        "drifted pause must be rejected, got {result:?}"
    );
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(s.seed.owner_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(active, vec![(s.episode_id, Some(s.t1))]);
    let total: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(s.seed.owner_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total, s.total_episodes);
    let wake: (String, DateTime<Utc>, Value) =
        sqlx::query_as("select state,run_at,payload from scheduled_jobs where id=$1")
            .bind(s.wake_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        wake,
        ("pending".to_string(), s.wake_run_at, s.wake_payload.clone())
    );
    assert!(!has_work_five_hour(&holds(&pool, s.pi_conv).await, s.t1));
    assert!(!resume_pending(&pool, s.pi_conv).await);
    let pi_wakes: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(s.pi_conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pi_wakes, 0);
}

#[tokio::test]
async fn one_shot_arm_keeps_active_timing_over_later_stored_pause() {
    let pool = canterlot_hub::testkit::db().await;
    let s = setup_shared_pause_and_timed_sibling(&pool, true).await;
    let later_pause_reset = s.t1 + TimeDelta::hours(3);
    let pauses: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(s.pi_conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut pauses = pauses.0;
    let mut changed = false;
    for reason in &mut pauses {
        if let PauseReason::LimitReached { resets_at, .. } = reason {
            *resets_at = Some(later_pause_reset);
            changed = true;
        }
    }
    assert!(changed);
    sqlx::query("update queue_state set pause_reasons=$2::jsonb where conversation_id=$1")
        .bind(s.pi_conv)
        .bind(serde_json::to_value(&pauses).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let recheck_before: (Uuid, Uuid, String, String, String, i64) = sqlx::query_as(
        "select episode_id,binding_machine_id,binding_harness,binding_group_kind,
                binding_provider_group,config_generation
           from quota_wake_rechecks where job_id=$1",
    )
    .bind(s.wake_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let outcome = crunch::resume_at_reset(
        &pool,
        s.seed.owner_id,
        s.pi_conv,
        "arm-later-pause",
        &LimitsConfig::default(),
        s.t1 - TimeDelta::hours(1),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(outcome, crunch::ResumeAtResetOutcome::Armed);
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(s.seed.owner_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        active,
        vec![(s.episode_id, Some(s.t1))],
        "stored pause timing must not rewind the active episode"
    );
    let total: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(s.seed.owner_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total, s.total_episodes);
    let wake: (String, DateTime<Utc>, Value) =
        sqlx::query_as("select state,run_at,payload from scheduled_jobs where id=$1")
            .bind(s.wake_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(wake.0, "pending");
    assert_eq!(wake.1, s.wake_run_at);
    assert_eq!(wake.2, s.wake_payload);
    let recheck_after: (Uuid, Uuid, String, String, String, i64) = sqlx::query_as(
        "select episode_id,binding_machine_id,binding_harness,binding_group_kind,
                binding_provider_group,config_generation
           from quota_wake_rechecks where job_id=$1",
    )
    .bind(s.wake_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recheck_after, recheck_before);
    let pi_holds = holds(&pool, s.pi_conv).await;
    assert!(
        has_work_five_hour(&pi_holds, s.t1),
        "one-shot hold uses the active reset: {pi_holds:?}"
    );
    let pi_wake: (DateTime<Utc>, Value) = sqlx::query_as(
        "select run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex@work:five_hour'",
    )
    .bind(s.pi_conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pi_wake.0, s.t1 + TimeDelta::seconds(20));
    assert_eq!(
        pi_wake.1["resets_at"],
        json!(s.t1.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    );
}

async fn one_shot_arm_rejects_delivery_drift(pool: &PgPool, next_model: &str) {
    let s = setup_shared_pause_and_timed_sibling(pool, true).await;
    let mut queue_holder = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(s.pi_conv)
        .fetch_one(&mut *queue_holder)
        .await
        .unwrap();
    let holder = pid(&mut queue_holder).await;
    let pool_resume = pool.clone();
    let owner = s.seed.owner_id;
    let pi_conv = s.pi_conv;
    let arm_now = s.t1 - TimeDelta::hours(1);
    let task = tokio::spawn(async move {
        crunch::resume_at_reset(
            &pool_resume,
            owner,
            pi_conv,
            "delivery-drift",
            &LimitsConfig::default(),
            arm_now,
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(pool, holder, 1).await;
    sqlx::query("update conversations set pending_settings=$2::jsonb where id=$1")
        .bind(s.pi_conv)
        .bind(json!({"model": next_model}))
        .execute(pool)
        .await
        .unwrap();
    queue_holder.rollback().await.unwrap();
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(crunch::CrunchError::InvalidState)),
        "delivery drift to {next_model} must be rejected, got {result:?}"
    );
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='codex' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(s.seed.owner_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(active, vec![(s.episode_id, Some(s.t1))]);
    let total: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(s.seed.owner_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(total, s.total_episodes);
    let wake: (String, DateTime<Utc>, Value) =
        sqlx::query_as("select state,run_at,payload from scheduled_jobs where id=$1")
            .bind(s.wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        wake,
        ("pending".to_string(), s.wake_run_at, s.wake_payload.clone())
    );
    assert!(!has_work_five_hour(&holds(pool, s.pi_conv).await, s.t1));
    assert!(!resume_pending(pool, s.pi_conv).await);
    let pi_wakes: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(s.pi_conv)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(pi_wakes, 0);
}

#[tokio::test]
async fn one_shot_arm_rejects_same_prefix_and_outside_delivery_drift() {
    let pool = canterlot_hub::testkit::db().await;
    one_shot_arm_rejects_delivery_drift(&pool, CODEX_MODEL_ALT).await;
    one_shot_arm_rejects_delivery_drift(&pool, OUTSIDE_MODEL).await;
}

async fn setup_weekly_exit_wake(
    pool: &PgPool,
) -> (
    testkit::Seed,
    Uuid,
    Uuid,
    DateTime<Utc>,
    Uuid,
    DateTime<Utc>,
    Value,
) {
    let seed = testkit::seed(pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let conversation = seed.conversation_id;
    report_harnesses(
        pool,
        owner,
        machine,
        vec![harness_info(
            "pi",
            "pi",
            "owner",
            &[CODEX_MODEL, CODEX_MODEL_ALT, OUTSIDE_MODEL],
        )],
    )
    .await;
    sqlx::query(
        "update machine_harnesses
            set settings_midsession=true, settings_midsession_effort=true
          where machine_id=$1 and harness='pi'",
    )
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(conversation)
    .bind(CODEX_MODEL)
    .execute(pool)
    .await
    .unwrap();
    let execution = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
        .bind(conversation)
        .execute(pool)
        .await
        .unwrap();
    let execution_id = execution.execution_id;
    let now = fixed_now();
    let weekly_reset = now + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','owner',960,$1,$2,true,$1,$3)
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=$3",
    )
    .bind(weekly_reset)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        owner,
        "codex",
        "owner",
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(has_weekly(&holds(pool, conversation).await, "codex"));
    sqlx::query(
        "update conversations set resume_pending=true, resume_pending_until=$2 where id=$1",
    )
    .bind(conversation)
    .bind(weekly_reset)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "update provider_limits set weekly_used_permille=100, weekly_low_count=2
          where provider='codex' and account='owner'",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        owner,
        "codex",
        "owner",
        &LimitsConfig::default(),
        now + TimeDelta::seconds(1),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (job_id, job_run_at, payload): (Uuid, DateTime<Utc>, Value) = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='weekly:codex'",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(payload["verified"], true);
    (
        seed,
        conversation,
        execution_id,
        now,
        job_id,
        job_run_at,
        payload,
    )
}

async fn locked_old_verified_wake_does_not_spend_newer_quota(
    pool: &PgPool,
    pre_epoch: bool,
    window: Window,
) {
    let (seed, conversation, execution_id, now, job_id, job_run_at, payload) =
        setup_weekly_exit_wake(pool).await;
    if pre_epoch {
        sqlx::query("delete from quota_wake_epochs where job_id=$1")
            .bind(job_id)
            .execute(pool)
            .await
            .unwrap();
    }
    let mut blocker = pool.begin().await.unwrap();
    let _: Uuid = sqlx::query_scalar("select id from scheduled_jobs where id=$1 for update")
        .bind(job_id)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    conversations::set_crunch(
        pool,
        seed.owner_id,
        conversation,
        "disable-old-verified",
        CrunchSetting {
            enabled: false,
            resume_text: None,
        },
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(!resume_pending(pool, conversation).await);
    conversations::set_crunch(
        pool,
        seed.owner_id,
        conversation,
        "enable-after-old-verified",
        CrunchSetting {
            enabled: true,
            resume_text: None,
        },
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let later = now + TimeDelta::seconds(10);
    let resets_at = match window {
        Window::FiveHour => now + TimeDelta::hours(3),
        Window::Weekly => now + TimeDelta::days(3),
        _ => unreachable!(),
    };
    let mut tx = pool.begin().await.unwrap();
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        seed.owner_id,
        &ExecutionRef {
            execution_id,
            conversation_id: conversation,
            machine_id: seed.machine_id,
        },
        &LimitReached {
            execution_id: execution_id.to_string(),
            provider: "codex".into(),
            window: proto_window(window),
            resets_at_ms: resets_at.timestamp_millis() as u64,
            input_command_id: String::new(),
            account: "owner".into(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        later,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(effect, LimitReachedEffect::Held { .. }));
    assert!(resume_pending(pool, conversation).await);
    let hold_key = format!("quota:codex:{}", window.as_str());
    let held = holds(pool, conversation).await;
    assert!(
        held.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window: held_window,
                wake_at,
                unmetered: false,
            } if provider == "codex"
                && account == "owner"
                && held_window == window.as_str()
                && *wake_at == resets_at
        )),
        "newer {window:?} hold must exist: {held:?}"
    );
    let new_wake: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'=$2",
    )
    .bind(conversation)
    .bind(&hold_key)
    .fetch_one(pool)
    .await
    .unwrap();
    blocker.rollback().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: job_id,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(conversation),
            run_at: job_run_at,
            payload: payload.clone(),
            attempts: 0,
        },
        &LimitsConfig::default(),
        later + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        outcome,
        JobOutcome::Cancelled("stale_epoch"),
        "old verified wake must not consume the newer {window:?} intent"
    );
    let old_wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(old_wake_inputs, 0, "no old wake input");
    assert_eq!(inputs(pool, conversation).await, 0);
    assert!(
        resume_pending(pool, conversation).await,
        "new intent retained"
    );
    let held = holds(pool, conversation).await;
    assert!(
        held.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                window: held_window,
                wake_at,
                ..
            } if provider == "codex"
                && held_window == window.as_str()
                && *wake_at == resets_at
        )),
        "newer hold survives old wake: {held:?}"
    );
    let new_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(new_wake)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(new_state, "pending");
    // Переход на модель вне подписки не должен запускать оставшийся от старого
    // пробуждения ввод или лишний ход.
    conversations::change_settings(
        pool,
        seed.owner_id,
        conversation,
        "switch-outside-after-old-wake",
        SettingsPatch {
            model: Some(OUTSIDE_MODEL.into()),
            effort: None,
            permission_mode: None,
            instruction_profile: None,
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(inputs(pool, conversation).await, 0);
    let executions_count: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(conversation)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(executions_count, 1, "no stray turn after switching outside");
}

#[tokio::test]
async fn locked_old_verified_weekly_wake_does_not_spend_newer_quota_intent() {
    let pool = canterlot_hub::testkit::db().await;
    for window in [Window::FiveHour, Window::Weekly] {
        for pre_epoch in [false, true] {
            locked_old_verified_wake_does_not_spend_newer_quota(&pool, pre_epoch, window).await;
        }
    }
}

async fn legitimate_verified_wake_resumes(pool: &PgPool, pre_epoch: bool) {
    let (seed, conversation, _execution_id, _now, job_id, job_run_at, payload) =
        setup_weekly_exit_wake(pool).await;
    if pre_epoch {
        sqlx::query("delete from quota_wake_epochs where job_id=$1")
            .bind(job_id)
            .execute(pool)
            .await
            .unwrap();
    }
    let mut tx = pool.begin().await.unwrap();
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: job_id,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(conversation),
            run_at: job_run_at,
            payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        job_run_at + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(outcome, JobOutcome::Done(_)),
        "legitimate verified wake must still resume: {outcome:?}"
    );
    assert_eq!(wake_texts(pool, conversation).await.len(), 1);
    assert!(!resume_pending(pool, conversation).await);
}

#[tokio::test]
async fn legitimate_verified_weekly_wake_resumes_with_typed_and_legacy_identity() {
    let pool = canterlot_hub::testkit::db().await;
    legitimate_verified_wake_resumes(&pool, false).await;
    legitimate_verified_wake_resumes(&pool, true).await;
}

#[tokio::test]
async fn verified_weekly_wake_with_operational_hold_notifies_parent_without_live_execution() {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, conversation, _execution_id, _now, job_id, job_run_at, payload) =
        setup_weekly_exit_wake(&pool).await;
    let parent = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query("update conversations set parent_conversation_id=$2,title='delegate' where id=$1")
        .bind(conversation)
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "update executions set state='stopped',outcome='normal_exit' where conversation_id=$1",
    )
    .bind(conversation)
    .execute(&pool)
    .await
    .unwrap();
    let operational = sqlx::types::Json(vec![HoldReason::NoLiveExecution]);
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(conversation)
        .bind(operational)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let outcome = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: job_id,
            kind: JobKind::Wake,
            owner_id: seed.owner_id,
            conversation_id: Some(conversation),
            run_at: job_run_at,
            payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        job_run_at + TimeDelta::seconds(30),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let JobOutcome::Done(result) = &outcome else {
        panic!("verified wake must reach no-live handling, got {outcome:?}");
    };
    assert_eq!(result["skipped"], json!("no_live_execution"));
    let notes: Vec<Value> = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where conversation_id=$1 and kind='session_task' and state='pending'
            and payload->>'action'='note'",
    )
    .bind(parent)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(notes.len(), 1, "parent receives the no-live note");
    assert_eq!(notes[0]["origin"]["from"], json!(conversation));
    assert_eq!(
        notes[0]["origin"]["event"]["reason"],
        json!("no_live_execution")
    );
    assert_eq!(inputs(&pool, conversation).await, 0);
    assert!(wake_texts(&pool, conversation).await.is_empty());
    assert!(resume_pending(&pool, conversation).await);
}

#[tokio::test]
async fn one_shot_resume_remains_effective_when_crunch_is_off() {
    let pool = canterlot_hub::testkit::db().await;
    let mut env = Env::new(&pool).await;
    let id = env.conversation(false, true).await;
    let now = fixed_now();
    let reset = now + TimeDelta::hours(1);
    env.limit_reached(id, "claude", Window::FiveHour, Some(reset), now)
        .await;
    let armed = crunch::resume_at_reset(
        &pool,
        env.owner,
        id,
        "one-shot-arm",
        &env.config,
        now + secs(1),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(armed, crunch::ResumeAtResetOutcome::Armed);
    let payload: Value = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(payload["one_shot"], json!(true));
    verified_reset(&env, reset).await;
    env.tick(reset + secs(60)).await;
    assert_eq!(
        wake_texts(&pool, id).await,
        vec![LimitsConfig::default().default_resume_text]
    );
    assert!(!resume_pending(&pool, id).await);
}

struct AssignedWakeSetup {
    seed: testkit::Seed,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution_id: Uuid,
    generation: i64,
    fact: LimitReached,
    episode_id: Uuid,
    old_job: Uuid,
    old_payload: Value,
    old_run_at: DateTime<Utc>,
    reset: DateTime<Utc>,
}

async fn setup_assigned_wake(pool: &PgPool) -> AssignedWakeSetup {
    let seed = testkit::seed(pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let conversation = seed.conversation_id;
    let model_a = "gpt-6.1";
    let model_b = "gpt-6.2";
    report_harnesses(
        pool,
        owner,
        machine,
        vec![harness_info("codex", "codex", "owner", &[model_a, model_b])],
    )
    .await;
    sqlx::query(
        "update machine_harnesses
            set settings_midsession=true, settings_midsession_effort=true
          where machine_id=$1 and harness='codex'",
    )
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "update conversations
            set harness='codex', model=$2, effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(conversation)
    .bind(model_a)
    .execute(pool)
    .await
    .unwrap();
    let execution = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
        .bind(conversation)
        .execute(pool)
        .await
        .unwrap();
    let execution_id = execution.execution_id;
    let generation = execution.generation;
    let command = submit_and_claim(pool, owner, conversation).await;
    let now = fixed_now();
    let reset = now + TimeDelta::hours(2);
    let fact = LimitReached {
        execution_id: execution_id.to_string(),
        provider: "codex".into(),
        window: LimitWindow::FiveHour as i32,
        resets_at_ms: reset.timestamp_millis() as u64,
        input_command_id: command.to_string(),
        account: "owner".into(),
        model: String::new(),
    };
    let mut tx = pool.begin().await.unwrap();
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        owner,
        &ExecutionRef {
            execution_id,
            conversation_id: conversation,
            machine_id: machine,
        },
        &fact,
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(effect, LimitReachedEffect::Held { .. }));
    let episode_id: Uuid = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription='codex' and account='owner'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
    .unwrap();
    let (old_job, old_payload, old_run_at): (Uuid, Value, DateTime<Utc>) = sqlx::query_as(
        "select id,payload,run_at from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex:five_hour'",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        sqlx::query_scalar::<_, Option<Uuid>>(
            "select episode_id from quota_wake_rechecks where job_id=$1",
        )
        .bind(old_job)
        .fetch_one(pool)
        .await
        .unwrap()
        .is_some()
    );
    AssignedWakeSetup {
        seed,
        owner,
        machine,
        conversation,
        execution_id,
        generation,
        fact,
        episode_id,
        old_job,
        old_payload,
        old_run_at,
        reset,
    }
}

#[tokio::test]
async fn setting_change_and_sj_do_not_invert_episode_fk_locks() {
    let pool = canterlot_hub::testkit::db().await;
    let s = setup_assigned_wake(&pool).await;
    let seed = &s.seed;
    let owner = s.owner;
    let machine = s.machine;
    let conversation = s.conversation;
    let execution_id = s.execution_id;
    let generation = s.generation;
    let fact = s.fact.clone();
    let episode_id = s.episode_id;
    let old_job = s.old_job;
    let old_payload = s.old_payload.clone();
    let old_run_at = s.old_run_at;
    let reset = s.reset;
    let model_b = "gpt-6.2";

    let mut blocker = pool.begin().await.unwrap();
    let _: Uuid = sqlx::query_scalar("select id from conversations where id=$1 for update")
        .bind(conversation)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let blocker_pid = pid(&mut blocker).await;
    let deadlocks_before = deadlocks(&pool).await;
    let pool_change = pool.clone();
    let change = tokio::spawn(async move {
        conversations::change_settings(
            &pool_change,
            owner,
            conversation,
            "same-pair-edit-before-sj",
            SettingsPatch {
                model: Some(model_b.into()),
                effort: None,
                permission_mode: None,
                instruction_profile: None,
            },
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(&pool, blocker_pid, 1).await;
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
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
                    body: Some(Body::LimitReached(fact)),
                }),
            },
        ],
    };
    let ingest = Ingest::new(pool.clone());
    let credential = seed.credential_digest();
    let sj = tokio::spawn(async move {
        ingest
            .apply_batch(machine, &credential, JournalKind::Sj, &batch)
            .await
    });
    waiting_behind(&pool, blocker_pid, 2).await;
    let mut probe = pool.begin().await.unwrap();
    let probe_ok = sqlx::query("select id from quota_episodes where id=$1 for key share nowait")
        .bind(episode_id)
        .execute(&mut *probe)
        .await
        .is_ok();
    probe.rollback().await.unwrap();
    blocker.rollback().await.unwrap();
    let change_result = change.await.unwrap();
    assert!(change_result.is_ok(), "change_settings failed");
    let sj_outcome = sj.await.unwrap().unwrap();
    assert_eq!(sj_outcome, IngestOutcome::Committed { up_to_seq: 2 });
    assert!(
        probe_ok,
        "episode pre-lock must be compatible with FK key share"
    );
    assert_eq!(deadlocks(&pool).await, deadlocks_before, "no deadlock");
    let old_state: (String, Option<Value>) =
        sqlx::query_as("select state,result from scheduled_jobs where id=$1")
            .bind(old_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(old_state.0, "cancelled");
    let pending: Vec<(Uuid, Value, Option<Uuid>)> = sqlx::query_as(
        "select j.id,j.payload,r.episode_id
           from scheduled_jobs j
           left join quota_wake_rechecks r on r.job_id=j.id
          where j.conversation_id=$1 and j.kind='wake' and j.state='pending'
            and j.payload->>'hold_key'='quota:codex:five_hour'
          order by j.id",
    )
    .bind(conversation)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pending.len(), 1, "single current wake: {pending:?}");
    assert_ne!(pending[0].0, old_job);
    assert_eq!(pending[0].2, Some(episode_id));
    let held = holds(&pool, conversation).await;
    assert!(held.iter().any(|hold| matches!(
        hold,
        HoldReason::QuotaExhausted { provider, window, wake_at, .. }
            if provider == "codex" && window == "five_hour" && *wake_at == reset
    )));
    let wake_inputs_before: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(wake_inputs_before, 0);
    let mut tx = pool.begin().await.unwrap();
    let late = crunch::handle_wake_in_tx(
        &mut tx,
        &ClaimedJob {
            id: old_job,
            kind: JobKind::Wake,
            owner_id: owner,
            conversation_id: Some(conversation),
            run_at: old_run_at,
            payload: old_payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        reset + TimeDelta::seconds(60),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(late, JobOutcome::Cancelled(_)),
        "old wake must have no late effect: {late:?}"
    );
    let pending_after: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex:five_hour'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending_after, 1);
    let wake_inputs_after: i64 = sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(wake_inputs_after, 0);
    // Гармонизация ссылки на эпизод: перепроверка нового задания читается.
    let recheck_episode: Uuid =
        sqlx::query_scalar("select episode_id from quota_wake_rechecks where job_id=$1")
            .bind(pending[0].0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recheck_episode, episode_id);
}

#[tokio::test]
async fn sj_holds_episode_before_queue_and_fk_key_share_still_succeeds() {
    let pool = canterlot_hub::testkit::db().await;
    let s = setup_assigned_wake(&pool).await;
    let mut queue_holder = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(s.conversation)
        .fetch_one(&mut *queue_holder)
        .await
        .unwrap();
    let holder = pid(&mut queue_holder).await;
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: s.execution_id.to_string(),
                        generation: s.generation as u64,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::LimitReached(s.fact.clone())),
                }),
            },
        ],
    };
    let ingest = Ingest::new(pool.clone());
    let credential = s.seed.credential_digest();
    let machine = s.machine;
    let sj = tokio::spawn(async move {
        ingest
            .apply_batch(machine, &credential, JournalKind::Sj, &batch)
            .await
    });
    waiting_behind(&pool, holder, 1).await;
    let mut writer = pool.begin().await.unwrap();
    let writer_result = sqlx::query("select id from quota_episodes where id=$1 for update nowait")
        .bind(s.episode_id)
        .fetch_optional(&mut *writer)
        .await;
    writer.rollback().await.unwrap();
    let writer_code = match writer_result {
        Err(sqlx::Error::Database(db)) => db.code().map(|code| code.into_owned()),
        Err(other) => panic!("unexpected writer probe error: {other:?}"),
        Ok(_) => None,
    };
    assert_eq!(
        writer_code.as_deref(),
        Some("55P03"),
        "SJ must already hold the episode before waiting on the queue"
    );
    let mut key_share = pool.begin().await.unwrap();
    sqlx::query("select id from quota_episodes where id=$1 for key share nowait")
        .bind(s.episode_id)
        .fetch_optional(&mut *key_share)
        .await
        .expect("FK KEY SHARE must be compatible with the episode pre-lock");
    key_share.rollback().await.unwrap();
    queue_holder.rollback().await.unwrap();
    let outcome = sj.await.unwrap().unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 2 });
}

struct OpenCodeOutsideSetup {
    owner: Uuid,
    api_conv: Uuid,
    go_wake_id: Uuid,
    go_wake_run_at: DateTime<Utc>,
    go_wake_payload: Value,
    episode_id: Uuid,
    go_reset: DateTime<Utc>,
    total_episodes: i64,
}

async fn setup_opencode_outside_with_go_sibling(
    pool: &PgPool,
    local_reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> OpenCodeOutsideSetup {
    let seed = testkit::seed(pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    report_harnesses(
        pool,
        owner,
        machine,
        vec![harness_info(
            "opencode",
            "opencode",
            "work",
            &[OPENCODE_GO_MODEL, OPENCODE_API_MODEL],
        )],
    )
    .await;
    let go_reset = now + TimeDelta::hours(4);
    let (go_conv, go_exec) =
        live_conversation(pool, owner, machine, "opencode", OPENCODE_GO_MODEL, true).await;
    let go_command = submit_and_claim(pool, owner, go_conv).await;
    let (api_conv, api_exec) =
        live_conversation(pool, owner, machine, "opencode", OPENCODE_API_MODEL, false).await;
    let api_command = submit_and_claim(pool, owner, api_conv).await;
    let go_target: String = sqlx::query_scalar(
        "select target_kind from quota_dispatch_assignments where command_id=$1",
    )
    .bind(go_command)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(go_target, "pair");
    let api_target: String = sqlx::query_scalar(
        "select target_kind from quota_dispatch_assignments where command_id=$1",
    )
    .bind(api_command)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(api_target, "outside");
    send_limit_fact(
        pool,
        &seed,
        &go_exec,
        "opencode",
        "work",
        go_command,
        Some(go_reset),
    )
    .await;
    send_limit_fact(
        pool,
        &seed,
        &api_exec,
        "opencode",
        "work",
        api_command,
        local_reset,
    )
    .await;
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].1, Some(go_reset));
    let episode_id = active[0].0;
    let total_episodes: i64 =
        sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await
            .unwrap();
    let (go_wake_id, go_wake_run_at, go_wake_payload): (Uuid, DateTime<Utc>, Value) =
        sqlx::query_as(
            "select id,run_at,payload from scheduled_jobs
              where conversation_id=$1 and kind='wake' and state='pending'
                and payload->>'hold_key'='quota:opencode@work:five_hour'",
        )
        .bind(go_conv)
        .fetch_one(pool)
        .await
        .unwrap();
    let go_recheck: Uuid =
        sqlx::query_scalar("select episode_id from quota_wake_rechecks where job_id=$1")
            .bind(go_wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(go_recheck, episode_id);
    let api_pauses: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(api_conv)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        api_pauses.0.iter().any(|reason| matches!(
            reason,
            PauseReason::LimitReached {
                provider: Some(provider),
                account,
                window: Some(window),
                resets_at,
                unmetered: true,
                ..
            } if provider == "opencode"
                && account == "work"
                && window == "five_hour"
                && *resets_at == local_reset
        )),
        "API pause must be local unmetered Outside: {:?}",
        api_pauses.0
    );
    OpenCodeOutsideSetup {
        owner,
        api_conv,
        go_wake_id,
        go_wake_run_at,
        go_wake_payload,
        episode_id,
        go_reset,
        total_episodes,
    }
}

async fn assert_go_episode_and_wake_unchanged(pool: &PgPool, s: &OpenCodeOutsideSetup) {
    let active: Vec<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='work'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(s.owner)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(active, vec![(s.episode_id, Some(s.go_reset))]);
    let total: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(s.owner)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(total, s.total_episodes);
    let go_wake: (String, DateTime<Utc>, Value) =
        sqlx::query_as("select state,run_at,payload from scheduled_jobs where id=$1")
            .bind(s.go_wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(go_wake.0, "pending");
    assert_eq!(go_wake.1, s.go_wake_run_at);
    assert_eq!(go_wake.2, s.go_wake_payload);
    let go_recheck: Uuid =
        sqlx::query_scalar("select episode_id from quota_wake_rechecks where job_id=$1")
            .bind(s.go_wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(go_recheck, s.episode_id);
}

async fn opencode_outside_arm_uses_own_local_reset(
    pool: &PgPool,
    local_reset: Option<DateTime<Utc>>,
) {
    let now = fixed_now();
    let s = setup_opencode_outside_with_go_sibling(pool, local_reset, now).await;
    let arm_now = now + TimeDelta::seconds(10);
    let config = LimitsConfig::default();
    let outcome = crunch::resume_at_reset(
        pool,
        s.owner,
        s.api_conv,
        if local_reset.is_some() {
            "api-outside-explicit"
        } else {
            "api-outside-unknown"
        },
        &config,
        arm_now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(outcome, crunch::ResumeAtResetOutcome::Armed);
    let expected_wake_at =
        local_reset.unwrap_or(arm_now + TimeDelta::from_std(config.unknown_reset_retry).unwrap());
    let held = holds(pool, s.api_conv).await;
    assert!(
        held.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                wake_at,
                unmetered: true,
            } if provider == "opencode"
                && account == "work"
                && window == "five_hour"
                && *wake_at == expected_wake_at
        )),
        "API one-shot must use its own local reset: {held:?}"
    );
    let (api_wake_id, api_run_at, api_payload): (Uuid, DateTime<Utc>, Value) = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:opencode@work:five_hour'",
    )
    .bind(s.api_conv)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        api_run_at,
        expected_wake_at + TimeDelta::from_std(config.reset_grace).unwrap()
    );
    assert_eq!(api_payload["unmetered"], json!(true));
    assert_eq!(api_payload["one_shot"], json!(true));
    match local_reset {
        Some(at) => assert_eq!(
            api_payload["resets_at"],
            json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        ),
        None => assert!(api_payload["resets_at"].is_null()),
    }
    let linked: i64 =
        sqlx::query_scalar("select count(*) from quota_wake_rechecks where job_id=$1")
            .bind(api_wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(linked, 0, "Outside API wake has no linked shared episode");
    let api_rechecks: i64 =
        sqlx::query_scalar("select count(*) from quota_wake_rechecks where conversation_id=$1")
            .bind(s.api_conv)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(api_rechecks, 0);
    let api_pauses: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(s.api_conv)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        !api_pauses
            .0
            .iter()
            .any(|reason| matches!(reason, PauseReason::LimitReached { .. }))
    );
    assert!(resume_pending(pool, s.api_conv).await);
    assert_go_episode_and_wake_unchanged(pool, &s).await;
}

#[tokio::test]
async fn opencode_outside_pause_keeps_own_reset_not_go_sibling_episode() {
    let pool = canterlot_hub::testkit::db().await;
    let base = fixed_now();
    opencode_outside_arm_uses_own_local_reset(&pool, Some(base + TimeDelta::minutes(45))).await;
    opencode_outside_arm_uses_own_local_reset(&pool, None).await;
}

#[tokio::test]
async fn outside_pause_reinstalled_under_same_wake_advances_only_arm_revision() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let now = fixed_now();
    let reset = now + TimeDelta::minutes(45);
    report_harnesses(
        &pool,
        owner,
        machine,
        vec![harness_info(
            "opencode",
            "opencode",
            "work",
            &[OPENCODE_API_MODEL],
        )],
    )
    .await;
    let (id, execution) =
        live_conversation(&pool, owner, machine, "opencode", OPENCODE_API_MODEL, false).await;
    let command = submit_and_claim(&pool, owner, id).await;
    let refuse = |offset| {
        let pool = &pool;
        let execution = &execution;
        async move {
            // Отдельные факты на границе применения лимита. Журнал и его дедупликация
            // здесь не участвуют, назначение команды создано штатной выдачей.
            let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
            let effect = limits::on_limit_reached_in_tx(
                &mut tx,
                owner,
                &canterlot_hub::blocks::ExecutionRef {
                    execution_id: execution.execution_id,
                    conversation_id: id,
                    machine_id: machine,
                },
                &LimitReached {
                    execution_id: execution.execution_id.to_string(),
                    provider: "opencode".into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: reset.timestamp_millis() as u64,
                    input_command_id: command.to_string(),
                    account: "work".into(),
                    model: String::new(),
                },
                &LimitsConfig::default(),
                now + TimeDelta::seconds(offset),
                Uuid::now_v7(),
            )
            .await
            .unwrap();
            assert_eq!(effect, limits::LimitReachedEffect::Paused);
            tx.commit().await.unwrap();
        }
    };
    let arm = |key, offset| {
        let pool = &pool;
        async move {
            assert_eq!(
                crunch::resume_at_reset(
                    pool,
                    owner,
                    id,
                    key,
                    &LimitsConfig::default(),
                    now + TimeDelta::seconds(offset),
                    Uuid::now_v7(),
                )
                .await
                .unwrap(),
                crunch::ResumeAtResetOutcome::Armed
            );
        }
    };
    let queue = || async {
        canterlot_hub::snapshot::conversation(&pool, owner, id, 10)
            .await
            .unwrap()
            .unwrap()
            .data
            .queue
    };
    let wake = || async {
        sqlx::query_as::<_, (Uuid, DateTime<Utc>, Value, i64, i64)>(
            "select j.id,j.run_at,j.payload,w.hold_generation,h.generation
             from scheduled_jobs j join quota_wake_epochs w on w.job_id=j.id
             join quota_hold_epochs h on h.conversation_id=j.conversation_id and h.reason_key=w.reason_key
             where j.conversation_id=$1 and j.kind='wake' and j.state='pending'",
        )
        .bind(id).fetch_one(&pool).await.unwrap()
    };

    refuse(0).await;
    arm("outside-first", 1).await;
    refuse(2).await;
    let before = queue().await;
    let original_wake = wake().await;
    assert!(matches!(
        before.pause_reasons.as_slice(),
        [PauseReason::LimitReached {
            unmetered: true,
            ..
        }]
    ));
    let quota_holds: Vec<_> = before
        .hold_reasons
        .iter()
        .filter(|hold| matches!(hold, canterlot_hub::model::HoldView::QuotaExhausted { .. }))
        .collect();
    assert!(
        matches!(
            quota_holds.as_slice(),
            [canterlot_hub::model::HoldView::QuotaExhausted { provider, account, window, wake_at }]
                if provider == "opencode" && account == "work" && window == "five_hour" && *wake_at == reset
        ),
        "{quota_holds:?}"
    );
    arm("outside-lost", 3).await;
    assert!(queue().await.pause_reasons.is_empty());
    assert_eq!(wake().await, original_wake);
    refuse(4).await;
    let after = queue().await;
    assert_eq!(before.pause_reasons, after.pause_reasons);
    assert_eq!(before.hold_reasons, after.hold_reasons);
    let revision: u64 = before.auto_resume_arm_revision.parse().unwrap();
    assert_eq!(after.auto_resume_arm_revision, (revision + 2).to_string());
    assert_eq!(
        before.auto_resume_cancel_revision,
        after.auto_resume_cancel_revision
    );
    arm("outside-lost", 5).await;
    assert_eq!(queue().await.pause_reasons, before.pause_reasons);
    arm("outside-fresh", 6).await;
    assert!(queue().await.pause_reasons.is_empty());
    assert_eq!(wake().await, original_wake);
}

#[tokio::test]
async fn unmetered_outside_pause_drift_to_subscription_is_rejected() {
    let pool = canterlot_hub::testkit::db().await;
    let now = fixed_now();
    let local_reset = now + TimeDelta::minutes(45);
    let s = setup_opencode_outside_with_go_sibling(&pool, Some(local_reset), now).await;
    let mut queue_holder = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(s.api_conv)
        .fetch_one(&mut *queue_holder)
        .await
        .unwrap();
    let holder = pid(&mut queue_holder).await;
    let pool_resume = pool.clone();
    let owner = s.owner;
    let api_conv = s.api_conv;
    let arm_now = now + TimeDelta::seconds(10);
    let task = tokio::spawn(async move {
        crunch::resume_at_reset(
            &pool_resume,
            owner,
            api_conv,
            "api-outside-drift",
            &LimitsConfig::default(),
            arm_now,
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(&pool, holder, 1).await;
    sqlx::query("update conversations set pending_settings=$2::jsonb where id=$1")
        .bind(s.api_conv)
        .bind(json!({"model": OPENCODE_GO_MODEL}))
        .execute(&pool)
        .await
        .unwrap();
    queue_holder.rollback().await.unwrap();
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(crunch::CrunchError::InvalidState)),
        "unmetered Outside pause must not become subscription evidence, got {result:?}"
    );
    assert!(holds(&pool, s.api_conv).await.is_empty());
    assert!(!resume_pending(&pool, s.api_conv).await);
    let api_wakes: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(s.api_conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(api_wakes, 0);
    let api_pauses: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(s.api_conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(api_pauses.0.iter().any(|reason| matches!(
        reason,
        PauseReason::LimitReached {
            provider: Some(provider),
            unmetered: true,
            ..
        } if provider == "opencode"
    )));
    assert_go_episode_and_wake_unchanged(&pool, &s).await;
}

#[tokio::test]
async fn pi_unmetered_outside_pause_revalidation_rejects_model_drift() {
    let pool = canterlot_hub::testkit::db().await;
    let env = Env::new(&pool).await;
    let id = env.conversation(false, true).await;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
         values($1,'pi','pi','Pi','owner',$2)
         on conflict (machine_id,harness) do update set models=excluded.models",
    )
    .bind(env.claude)
    .bind(json!([
        {"id": "kimi-coding/k3", "title": "Kimi"},
        {"id": "home-gemma/27b", "title": "Gemma"}
    ]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("update conversations set harness='pi', model='home-gemma/27b' where id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let now = fixed_now();
    let reset = now + TimeDelta::hours(2);
    let effect = env
        .limit_reached(id, "pi", Window::FiveHour, Some(reset), now)
        .await;
    assert_eq!(effect, LimitReachedEffect::Paused);
    let mut queue_holder = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(id)
        .fetch_one(&mut *queue_holder)
        .await
        .unwrap();
    let holder = pid(&mut queue_holder).await;
    let pool_resume = pool.clone();
    let owner = env.owner;
    let task = tokio::spawn(async move {
        crunch::resume_at_reset(
            &pool_resume,
            owner,
            id,
            "pi-outside-drift",
            &LimitsConfig::default(),
            now + TimeDelta::seconds(10),
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(&pool, holder, 1).await;
    sqlx::query("update conversations set pending_settings=$2::jsonb where id=$1")
        .bind(id)
        .bind(json!({"model": "kimi-coding/k3"}))
        .execute(&pool)
        .await
        .unwrap();
    queue_holder.rollback().await.unwrap();
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(crunch::CrunchError::InvalidState)),
        "Pi unmetered Outside pause must reject drift to subscription, got {result:?}"
    );
    assert!(holds(&pool, id).await.is_empty());
    assert!(!resume_pending(&pool, id).await);
    let wakes: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(wakes, 0);
    let episodes: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(env.owner)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(episodes, 0);
    let pauses: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(pauses.0.iter().any(|reason| matches!(
        reason,
        PauseReason::LimitReached {
            provider: Some(provider),
            unmetered: true,
            ..
        } if provider == "pi"
    )));
}
