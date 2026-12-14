//! Основание общей квоты: снимок владельца и чистый определитель, ревизуемые
//! ручные привязки, неизменяемые назначения выдачи, эпизоды, разрешения резерва
//! и проверки пробуждений на настоящей базе хаба.

use canterlot_hub::{
    config::LimitsConfig,
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    machine_info,
    quota_identity::{
        BindingAvailability, BindingIdentity, BindingKey, BindingTarget, ConflictReason,
        LegacyReason, ModelEvidence, ProviderGroup, QuotaIdentity, QuotaPair, ReadingState,
        ResolutionOrigin, binding_views, validate_target,
    },
    quota_snapshot::{load_snapshot_in_tx, snapshot},
    quota_store::{
        AssignmentRecord, CommandAssignment, EpisodeKind, GrantValidation, QuotaStoreError,
        ReserveGrantRequest, WakeCheck, WakeRecheckRecord, WakeRecheckRequest,
        bump_binding_generation_in_tx, bump_config_generation_in_tx,
        dispatch_assignment_for_attempt_in_tx, dispatch_assignment_for_command_in_tx,
        ensure_active_episode_in_tx, grant_reserve_in_tx, record_dispatch_assignment_in_tx,
        record_wake_recheck_in_tx, reset_override_in_tx, set_override_in_tx,
        validate_reserve_grant_in_tx, validate_wake_recheck_in_tx,
    },
    testkit,
};
use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap()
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

async fn create_command(
    pool: &PgPool,
    owner: Uuid,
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
    let _ = owner;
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
    let local_work = new_machine(&pool, owner, "local-codex-work").await;
    let pi_mixed = new_machine(&pool, owner, "pi-mixed").await;
    report(
        &pool,
        owner,
        local_work,
        vec![harness("codex", "codex", "work", &["gpt-6.1"])],
    )
    .await;
    report(
        &pool,
        owner,
        pi_mixed,
        vec![harness("pi", "pi", "owner", &["openai-codex/gpt-6.1"])],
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
    let (command, _, _) = create_command(&pool, owner, machine, conversation).await;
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
        validate_wake_recheck_in_tx(&mut conn, owner, job, &binding, now()).await?,
        WakeCheck::Missing
    );
    Ok(())
}

async fn immutable_assignment_retry_replay_and_missing_attempt(pool: PgPool) -> TestResult {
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
    let snap = snapshot(&pool, owner).await?;
    let resolved = resolve_on(&snap, owner, machine, "codex", "gpt-6.1");
    let QuotaIdentity::Subscription {
        pair: effective_pair,
        identity,
        ..
    } = resolved
    else {
        panic!("expected codex/owner");
    };
    let (command, execution, generation) =
        create_command(&pool, owner, machine, conversation).await;
    let episode = ensure_active_episode_in_tx(
        &mut *pool.acquire().await?,
        owner,
        &effective_pair,
        EpisodeKind::Quota,
        Window::Weekly,
        Some(now() + Duration::days(3)),
        now(),
    )
    .await?;
    let assignment = canterlot_hub::quota_store::DispatchAssignment {
        owner_id: owner,
        command_id: command,
        dispatch_attempt: 1,
        conversation_id: conversation,
        machine_id: machine,
        execution_id: execution,
        execution_generation: generation,
        harness: "codex".into(),
        group: ProviderGroup::Native,
        physical_account: "owner".into(),
        sent_model: "gpt-6.1".into(),
        model_evidence: ModelEvidence::Confirmed,
        target: BindingTarget::Pair(effective_pair),
        binding: identity,
        config_generation: 0,
        episode_id: Some(episode.id),
    };
    let mut conn = pool.acquire().await?;
    assert!(matches!(
        record_dispatch_assignment_in_tx(&mut conn, &assignment).await?,
        AssignmentRecord::Created(_)
    ));
    assert!(matches!(
        record_dispatch_assignment_in_tx(&mut conn, &assignment).await?,
        AssignmentRecord::Replayed(_)
    ));
    let mut changed = assignment.clone();
    changed.sent_model = "gpt-6.1-other".into();
    assert!(matches!(
        record_dispatch_assignment_in_tx(&mut conn, &changed).await,
        Err(QuotaStoreError::AssignmentConflict)
    ));
    // Неизменяемость держит и сама база.
    let update = sqlx::query(
        "update quota_dispatch_assignments set sent_model='changed' where command_id=$1",
    )
    .bind(command)
    .execute(&mut *conn)
    .await;
    assert!(update.is_err());
    let mut second = assignment.clone();
    second.dispatch_attempt = 2;
    assert!(matches!(
        record_dispatch_assignment_in_tx(&mut conn, &second).await?,
        AssignmentRecord::Created(_)
    ));
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, command).await?,
        CommandAssignment::Ambiguous
    );
    assert_eq!(
        dispatch_assignment_for_attempt_in_tx(&mut conn, command, 1).await?,
        Some(assignment)
    );
    assert_eq!(
        dispatch_assignment_for_attempt_in_tx(&mut conn, command, 3).await?,
        None
    );
    assert_eq!(
        dispatch_assignment_for_command_in_tx(&mut conn, Uuid::now_v7()).await?,
        CommandAssignment::Missing
    );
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
        validate_wake_recheck_in_tx(&mut conn, owner, job1, &binding2, t0).await?,
        WakeCheck::Current(_)
    ));
    // A→B→A для пробуждения.
    let g3 = bump_binding_generation_in_tx(&mut conn, owner, &key).await?;
    assert_eq!(g3, 3);
    assert!(matches!(
        validate_wake_recheck_in_tx(&mut conn, owner, job1, &binding2, t0).await?,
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
        validate_wake_recheck_in_tx(&mut conn, owner, job2, &binding3, t0).await?,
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
        validate_wake_recheck_in_tx(&mut conn, owner, job3, &binding3, t0).await?,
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
        validate_wake_recheck_in_tx(&mut conn, owner, job3, &binding3, t0).await?,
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
        override_write_rolls_back_in_transaction,
    );
}
