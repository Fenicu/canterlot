use super::*;

use std::sync::Arc;
use std::time::Duration;

use canterlot_proto::go_declarations::SCHEMA_VERSION;
use canterlot_proto::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoSourceDeclaration, GoSourceState,
    GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus,
};
use chrono::{Duration as ChronoDuration, TimeDelta};
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    config::{HubTimers, LimitsConfig, PriceConfig},
    dispatcher::Dispatcher,
    go_declarations::{self, DeclarationOutcome},
    go_named::{AuthorizedGoChoice, GoPricing, NamedAuthority, NamedValidationContext},
    go_policy::{self, ExplicitApprovalRequest, PolicyNamedAuthority},
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
        RecordedPollReply,
    },
    pricing::PriceBook,
    scheduler::Scheduler,
    session::Registry,
    session_tools::routing::{self, Candidate, Policy, ProviderThresholds, TaskType},
    testkit::{self, FakeSession, Seed},
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const TASK: &str = "go_schedule_task";
const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/test-free-model";
const ACC_A: &str = "go-a";
const ACC_B: &str = "go-b";

fn at(seconds: i64) -> DateTime<Utc> {
    Utc::now() - ChronoDuration::seconds(60) + ChronoDuration::seconds(seconds)
}

fn price_book() -> PriceBook {
    let mut overrides = std::collections::BTreeMap::new();
    overrides.insert(
        MODEL_FREE.to_owned(),
        PriceConfig {
            input: 0.0,
            output: 0.0,
            cache_read: Some(0.0),
            cache_write: None,
        },
    );
    PriceBook::with_overrides(&overrides)
}

fn configured_authority() -> Arc<dyn NamedAuthority> {
    Arc::new(PolicyNamedAuthority::new(price_book()))
}

fn profile_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4650_0000_0000_7000_8000_0000_0000_1011),
        ACC_B => Uuid::from_u128(0x4650_0000_0000_7000_8000_0000_0000_1012),
        other => panic!("unknown synthetic account {other}"),
    }
}

fn revision_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4650_0000_0000_7000_8000_0000_0000_2011),
        ACC_B => Uuid::from_u128(0x4650_0000_0000_7000_8000_0000_0000_2012),
        other => panic!("unknown synthetic account {other}"),
    }
}

fn candidate(harness: &str, model: &str) -> Candidate {
    Candidate {
        harness: harness.to_owned(),
        model: model.to_owned(),
        effort: Some("medium".into()),
        levels: None,
        preset: None,
        nudge: None,
        exclude_workdirs: Vec::new(),
        watchdog_minutes: None,
    }
}

fn policy(candidates: Vec<Candidate>) -> Policy {
    Policy {
        task_types: std::collections::BTreeMap::from([(
            TASK.to_owned(),
            TaskType {
                title: "Synthetic Go schedule task".into(),
                candidates,
                preset: None,
                isolated: Some(false),
                expected_minutes: 60,
            },
        )]),
        providers: std::collections::BTreeMap::from([(
            "opencode".to_owned(),
            ProviderThresholds {
                max_weekly_percent: Some(100.0),
                max_five_hour_percent: Some(100.0),
                max_monthly_percent: Some(100.0),
                max_weekly_fable_percent: None,
            },
        )]),
        unlimited_models: Vec::new(),
        max_parallel: std::collections::BTreeMap::new(),
        unknown_limits: routing::UnknownLimits::Allow,
    }
}

struct Fixture {
    pool: PgPool,
    seed: Seed,
    scheduler: Scheduler,
    connection: Uuid,
    restore: Uuid,
    _session: FakeSession,
}

impl Fixture {
    fn owner(&self) -> Uuid {
        self.seed.owner_id
    }

    fn machine(&self) -> Uuid {
        self.seed.machine_id
    }

    async fn save_permissions(&self, account: &str, auto: bool, delegates: bool) -> TestResult {
        let mut tx = crate::db::begin(&self.pool).await?;
        let current =
            go_policy::load_account_permissions_in_tx(&mut tx, self.owner(), account).await?;
        go_policy::save_account_permissions_in_tx(
            &mut tx,
            self.owner(),
            account,
            auto,
            delegates,
            current.revision,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    fn named_context(&self) -> NamedValidationContext {
        NamedValidationContext::with_authority(
            self.connection,
            self.restore,
            Duration::from_secs(300),
            self.scheduler.named_authority(),
        )
    }

    async fn choice_for(&self, account: &str) -> TestResult2<AuthorizedGoChoice> {
        let mut conn = self.pool.acquire().await?;
        let launch = go_declarations::load_launch_set_in_tx(
            &mut conn,
            self.owner(),
            self.machine(),
            self.connection,
            self.restore,
            "opencode",
            account,
        )
        .await?
        .ok_or("declaration missing")?;
        Ok(AuthorizedGoChoice::new(
            self.owner(),
            self.machine(),
            "opencode",
            account,
            launch.profile_id,
            launch.binding_revision,
            launch.account_revision,
            launch.catalog_generation,
            MODEL_PAID,
            GoPricing::Paid,
        ))
    }

    async fn set_policy(&self, candidates: Vec<Candidate>) -> TestResult {
        let mut tx = crate::db::begin(&self.pool).await?;
        routing::save_policy(&mut tx, self.owner(), Some(&policy(candidates)), None).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn publish_snapshot(&self, account: &str, usage: u32) -> TestResult {
        let authenticated = AuthenticatedConnection {
            machine_id: self.machine(),
            connection_id: self.connection,
        };
        {
            let mut tx = crate::db::begin(&self.pool).await?;
            go_usage::set_poll_source_in_tx(
                &mut tx,
                self.owner(),
                account,
                PollSource {
                    machine_id: self.machine(),
                    profile_id: profile_for(account),
                    binding_revision: revision_for(account),
                },
                at(0),
            )
            .await?;
            tx.commit().await?;
        }
        let started = start_poll_committed(
            &self.pool,
            self.owner(),
            self.machine(),
            self.connection,
            self.restore,
            account,
        )
        .await?;
        let window = |percent: u32, reset: DateTime<Utc>| GoUsagePollWindow {
            status: GoUsageWindowStatus::Ok as i32,
            percent: Some(percent),
            resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset"),
            resets_at_nanos: reset.timestamp_subsec_nanos(),
        };
        let fetched = at(2);
        let reply = GoUsagePollResult {
            account: started.request.account.clone(),
            profile_id: started.request.profile_id.to_string(),
            binding_revision: started.request.binding_revision.to_string(),
            attempt: started.request.attempt,
            restore_generation: started.request.restore_generation.to_string(),
            connection_id: started.request.connection_id.to_string(),
            success: Some(GoUsagePollSuccess {
                fetched_at_ms: u64::try_from(fetched.timestamp_millis()).expect("positive ms"),
                rolling: Some(window(usage, fetched + ChronoDuration::minutes(2))),
                weekly: Some(window(usage, fetched + ChronoDuration::minutes(2))),
                monthly: Some(window(usage, fetched + ChronoDuration::minutes(2))),
            }),
            failure: None,
        };
        let mut tx = crate::db::begin(&self.pool).await?;
        let recorded = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: self.owner(),
                connection: authenticated,
                restore_generation: self.restore,
                hub_received_at: at(6),
                next_due_at: at(300),
            },
            &reply,
        )
        .await?;
        assert!(matches!(recorded, RecordedPollReply::Published { .. }));
        tx.commit().await?;
        Ok(())
    }
}

type TestResult2<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn apply_declarations(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    accounts: &[&'static str],
    models: &[&'static str],
) -> TestResult {
    let sources = accounts
        .iter()
        .map(|account| GoSourceDeclaration {
            account: (*account).to_owned(),
            profile_id: profile_for(account).to_string(),
            binding_revision: revision_for(account).to_string(),
            source_state: GoSourceState::Ready as i32,
        })
        .collect();
    let launches = accounts
        .iter()
        .map(|account| GoLaunchDeclaration {
            harness: "opencode".to_owned(),
            account: (*account).to_owned(),
            profile_id: profile_for(account).to_string(),
            binding_revision: revision_for(account).to_string(),
            catalog_state: GoCatalogState::Ready as i32,
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            model_details: models
                .iter()
                .map(|model| canterlot_proto::worker::v1::GoLaunchModel {
                    model: (*model).to_owned(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                })
                .collect(),
        })
        .collect();
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        connection,
        restore,
        true,
        Some(&GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources,
            launches,
        }),
        at(0),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    Ok(())
}

async fn mark_named(pool: &PgPool, owner: Uuid, machine: Uuid, account: &str) -> TestResult {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1,'opencode',$2,'named','fresh',$3,$4,$5,$3)
         on conflict (owner_id, provider, account) do update set
           mode='named', origin='fresh', converted_at=excluded.converted_at,
           confirmation_id=excluded.confirmation_id,
           polling_machine_id=excluded.polling_machine_id,
           updated_at=excluded.updated_at",
    )
    .bind(owner)
    .bind(account)
    .bind(at(0))
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(pool)
    .await?;
    Ok(())
}

async fn start_poll_committed(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    account: &str,
) -> TestResult2<go_usage::StartedPoll> {
    let authenticated = AuthenticatedConnection {
        machine_id: machine,
        connection_id: connection,
    };
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query("update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2")
        .bind(owner)
        .bind(account)
        .execute(&mut *tx)
        .await?;
    go_usage::request_poll_in_tx(&mut tx, owner, account, at(0)).await?;
    tx.commit().await?;
    let mut tx = crate::db::begin(pool).await?;
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: owner,
            account: account.to_owned(),
            connection: authenticated,
            restore_generation: restore,
            reply_deadline: at(60),
        },
        at(0),
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected started poll, got {other:?}"),
    };
    tx.commit().await?;
    Ok(started)
}

async fn fixture(accounts: &[&'static str], usage: &[(&str, u32)]) -> TestResult2<Fixture> {
    fixture_with(accounts, &[MODEL_PAID], usage, Some(configured_authority())).await
}

async fn fixture_models(
    accounts: &[&'static str],
    models: &[&'static str],
    usage: &[(&str, u32)],
) -> TestResult2<Fixture> {
    fixture_with(accounts, models, usage, Some(configured_authority())).await
}

async fn fixture_closed(accounts: &[&'static str], usage: &[(&str, u32)]) -> TestResult2<Fixture> {
    fixture_with(accounts, &[MODEL_PAID], usage, None).await
}

async fn fixture_with(
    accounts: &[&'static str],
    models: &[&'static str],
    usage: &[(&str, u32)],
    authority: Option<Arc<dyn NamedAuthority>>,
) -> TestResult2<Fixture> {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    sqlx::query(
        "update conversations set model='synthetic-small',effort='high',permission_mode='bypass' where id=$1",
    )
    .bind(seed.conversation_id)
    .execute(&pool)
    .await?;
    let existing: Option<Uuid> = sqlx::query_scalar("select restore_generation from installation")
        .fetch_optional(&pool)
        .await?;
    let restore = match existing {
        Some(restore) => restore,
        None => {
            let restore = Uuid::now_v7();
            sqlx::query(
                "insert into installation(installation_id, restore_generation, owner_id)
                 values($1,$2,$3)",
            )
            .bind(Uuid::now_v7())
            .bind(restore)
            .bind(seed.owner_id)
            .execute(&pool)
            .await?;
            restore
        }
    };
    sqlx::query(
        "update machines set capabilities=array['pilot_v1'], allowed_roots=$2::jsonb where id=$1",
    )
    .bind(seed.machine_id)
    .bind(json!(["/tmp"]).to_string())
    .execute(&pool)
    .await?;
    let whitelist: Vec<Value> = models
        .iter()
        .map(|model| json!({"harness": "opencode", "model": model}))
        .collect();
    sqlx::query(
        "update owners set spawn_whitelist=$2::jsonb, spawn_whitelist_revision=1 where id=$1",
    )
    .bind(seed.owner_id)
    .bind(Value::Array(whitelist).to_string())
    .execute(&pool)
    .await?;
    let catalog_models: Vec<Value> = models
        .iter()
        .map(|model| {
            json!({
                "id": model,
                "title": model,
                "efforts": ["medium", "high"],
                "images": false,
                "context_window": 100000,
                "free": false
            })
        })
        .collect();
    sqlx::query(
        "insert into machine_harnesses
           (machine_id,harness,provider,title,settings_midsession,permission_modes,
            models,settings_midsession_effort,account)
         values($1,'opencode','opencode','opencode',true,
                '[\"bypass\",\"owner\",\"ask\",\"read_only\"]'::jsonb,$2,true,'owner')
         on conflict (machine_id,harness) do update set
           provider=excluded.provider, permission_modes=excluded.permission_modes,
           models=excluded.models, account='owner'",
    )
    .bind(seed.machine_id)
    .bind(Value::Array(catalog_models))
    .execute(&pool)
    .await?;
    let registry = Registry::new(HubTimers::default());
    let session = testkit::fake_session(&registry, seed.machine_id, &["pilot_v1"], true);
    let connection = registry
        .connection_id(seed.machine_id)
        .expect("test connection id");
    apply_declarations(
        &pool,
        seed.owner_id,
        seed.machine_id,
        connection,
        restore,
        accounts,
        models,
    )
    .await?;
    let (dispatcher, _rx) = Dispatcher::channel();
    let mut scheduler = Scheduler::new(pool.clone(), dispatcher, Default::default())
        .with_limits(registry.clone(), LimitsConfig::default());
    if let Some(authority) = authority {
        scheduler = scheduler.with_named_authority(authority);
    }
    let f = Fixture {
        pool,
        seed,
        scheduler,
        connection,
        restore,
        _session: session,
    };
    for account in accounts {
        mark_named(&f.pool, f.owner(), f.machine(), account).await?;
        let percent = usage
            .iter()
            .find(|(name, _)| name == account)
            .map_or(20, |(_, value)| *value);
        f.publish_snapshot(account, percent).await?;
    }
    f.set_policy(
        models
            .iter()
            .map(|model| candidate("opencode", model))
            .collect(),
    )
    .await?;
    Ok(f)
}

fn new_schedule(target: ScheduleTarget) -> NewSchedule {
    NewSchedule {
        name: "Плановая Go-проверка".into(),
        cron: "0 9 * * *".into(),
        timezone: Some("Europe/Moscow".into()),
        target,
        prompt: "посмотреть коммиты".into(),
        precheck: None,
        precheck_timeout_seconds: None,
        catch_up_minutes: Some(60),
        overlap: Some(OverlapPolicy::Allow),
        title_template: None,
    }
}

fn new_chat_target(machine_id: Uuid) -> ScheduleTarget {
    ScheduleTarget::NewSession {
        machine_id,
        workdir: "/tmp/w".into(),
        route: Some(RouteTarget {
            task_type: TASK.into(),
            level: None,
        }),
        executor: None,
        preset: None,
        permission_mode: Some("ask".into()),
        group_id: None,
    }
}

async fn create(
    f: &Fixture,
    target: ScheduleTarget,
    intent: ScheduleGoIntent,
    agent: bool,
) -> TestResult2<Uuid> {
    let schedule = create_with_go_intent(
        &f.pool,
        f.owner(),
        &format!("schedule-go-{}", Uuid::now_v7()),
        new_schedule(target),
        intent,
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    if agent {
        sqlx::query(
            "update schedules set agent_origin=true,agent_origin_harness='opencode',
                    agent_origin_mode='ask',agent_origin_machine_id=$2 where id=$1",
        )
        .bind(schedule.id)
        .bind(f.machine())
        .execute(&f.pool)
        .await?;
    }
    Ok(schedule.id)
}

async fn due_and_tick(f: &Fixture, id: Uuid, at: DateTime<Utc>) -> TestResult2<Uuid> {
    sqlx::query("update schedules set next_fire_at=$2 where id=$1")
        .bind(id)
        .bind(at)
        .execute(&f.pool)
        .await?;
    f.scheduler().tick(at + TimeDelta::seconds(1)).await?;
    let run_id: Uuid = sqlx::query_scalar(
        "select id from schedule_runs where schedule_id=$1 order by created_at desc limit 1",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await?;
    Ok(run_id)
}

async fn wait_state(pool: &PgPool, run_id: Uuid, expected: &str) -> Value {
    for _ in 0..20_000 {
        let (state, detail): (String, Value) =
            sqlx::query_as("select state,detail from schedule_runs where id=$1")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .unwrap();
        if state == expected {
            return detail;
        }
        tokio::task::yield_now().await;
    }
    panic!("run {run_id} never reached {expected}");
}

async fn wait_settled(pool: &PgPool, run_id: Uuid) -> (String, Value) {
    for _ in 0..20_000 {
        let (state, detail): (String, Value) =
            sqlx::query_as("select state,detail from schedule_runs where id=$1")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .unwrap();
        if !matches!(state.as_str(), "claimed" | "prechecking") {
            return (state, detail);
        }
        tokio::task::yield_now().await;
    }
    panic!("run {run_id} never settled");
}

async fn count(pool: &PgPool, query: &'static str, owner: Uuid) -> TestResult2<i64> {
    Ok(sqlx::query_scalar(query)
        .bind(owner)
        .fetch_one(pool)
        .await?)
}

async fn command_row(
    pool: &PgPool,
    conversation_id: Uuid,
    kind: &str,
) -> TestResult2<crate::outbox::CommandRow> {
    Ok(sqlx::query_as(
        "select id,machine_id,conversation_id,execution_id,execution_generation,
                kind,payload,dispatch_attempt
           from commands where conversation_id=$1 and kind=$2 order by id limit 1",
    )
    .bind(conversation_id)
    .bind(kind)
    .fetch_one(pool)
    .await?)
}

async fn latest_command_row(
    pool: &PgPool,
    conversation_id: Uuid,
    kind: &str,
) -> TestResult2<crate::outbox::CommandRow> {
    Ok(sqlx::query_as(
        "select id,machine_id,conversation_id,execution_id,execution_generation,
                kind,payload,dispatch_attempt
           from commands where conversation_id=$1 and kind=$2
          order by created_at desc, id desc limit 1",
    )
    .bind(conversation_id)
    .bind(kind)
    .fetch_one(pool)
    .await?)
}

async fn named_claim_allowed(f: &Fixture, conversation_id: Uuid, kind: &str) -> TestResult2<bool> {
    let row = command_row(&f.pool, conversation_id, kind).await?;
    let context = f.named_context();
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    let claimed =
        crate::outbox::claim_for_send_for_named_context(&f.pool, &row, &capabilities, context)
            .await?;
    Ok(claimed.is_some())
}

#[tokio::test]
async fn personal_owner_schedule_on_private_profile_uses_named_account() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let id = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let run_id = due_and_tick(&f, id, Utc::now() - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, run_id, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(run_id)
            .fetch_one(&f.pool)
            .await?;
    let binding: (String, String, Uuid) = sqlx::query_as(
        "select account,harness,profile_id from go_chat_bindings where conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(binding.0, ACC_A);
    assert_eq!(binding.1, "opencode");
    assert_eq!(binding.2, profile_for(ACC_A));
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, 1);
    // Личный выбор владельца не требует включённых прав Авто или делегатов.
    let mut conn = f.pool.acquire().await?;
    let permissions =
        go_policy::load_account_permissions_in_tx(&mut conn, f.owner(), ACC_A).await?;
    assert!(!permissions.auto_enabled && !permissions.delegates_allowed);
    let policy: (String, String, String, Option<Uuid>) = sqlx::query_as(
        "select p.actor,p.origin,p.intent,p.approval_id
           from go_command_policies p join inputs i on i.command_id=p.command_id
          where i.conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        policy,
        ("owner".into(), "schedule".into(), "explicit".into(), None)
    );
    Ok(())
}

#[tokio::test]
async fn cosmetic_edit_does_not_launder_agent_origin_to_owner() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let id = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        true,
    )
    .await?;
    let mut conn = f.pool.acquire().await?;
    let patch = PatchSchedule {
        base_revision: 1,
        name: Some("Только имя".into()),
        cron: None,
        timezone: None,
        target: None,
        prompt: None,
        precheck: None,
        precheck_timeout_seconds: None,
        catch_up_minutes: None,
        overlap: None,
        title_template: None,
    };
    update_in_tx(
        &mut conn,
        f.owner(),
        id,
        patch,
        None,
        Utc::now(),
        Uuid::now_v7(),
        None,
    )
    .await?;
    let origin: (bool, Option<String>, Option<String>, Option<Uuid>) = sqlx::query_as(
        "select agent_origin,agent_origin_harness,agent_origin_mode,agent_origin_machine_id
           from schedules where id=$1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(
        origin,
        (
            true,
            Some("opencode".into()),
            Some("ask".into()),
            Some(f.machine())
        )
    );
    assert_eq!(
        go_intent_in_tx(&mut conn, f.owner(), id).await?,
        Some(ScheduleGoIntent::Explicit(ACC_A.into()))
    );
    drop(conn);
    // После косметической правки расписание по-прежнему агентское: без права
    // делегатов запуск не создаёт сессию.
    let run_id = due_and_tick(&f, id, Utc::now() - TimeDelta::seconds(30)).await?;
    let (state, detail) = wait_settled(&f.pool, run_id).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from conversations where owner_id=$1",
            f.owner()
        )
        .await?,
        1,
        "the seed conversation is the only one"
    );
    Ok(())
}

#[tokio::test]
async fn revoked_delegate_stops_next_run_and_pending_transmission() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let id = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        true,
    )
    .await?;
    let base = Utc::now();
    let first = due_and_tick(&f, id, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, first, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first)
            .fetch_one(&f.pool)
            .await?;
    let policy: (String, String, String, Option<Uuid>) = sqlx::query_as(
        "select actor,origin,intent,approval_id from go_command_policies
          where conversation_id=$1 order by created_at limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        policy,
        (
            "delegate".into(),
            "schedule".into(),
            "explicit".into(),
            None
        )
    );
    // Отзыв до передачи: уже поставленная именованная команда не захватывается.
    f.save_permissions(ACC_A, true, false).await?;
    assert!(!named_claim_allowed(&f, conversation_id, "go_start").await?);
    // И следующий запуск расписания тоже не создаёт назначение.
    let conversations_before = count(
        &f.pool,
        "select count(*) from conversations where owner_id=$1",
        f.owner(),
    )
    .await?;
    let second = due_and_tick(&f, id, base + TimeDelta::seconds(30)).await?;
    let (state, detail) = wait_settled(&f.pool, second).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from conversations where owner_id=$1",
            f.owner()
        )
        .await?,
        conversations_before
    );
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, 1);
    Ok(())
}

#[tokio::test]
async fn revoked_auto_stops_next_run_and_pending_transmission() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let id = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Auto,
        true,
    )
    .await?;
    let base = Utc::now();
    let first = due_and_tick(&f, id, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, first, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first)
            .fetch_one(&f.pool)
            .await?;
    let policy: (String, String, String) = sqlx::query_as(
        "select actor,origin,intent from go_command_policies where conversation_id=$1 order by created_at limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        policy,
        ("delegate".into(), "schedule".into(), "auto".into())
    );
    f.save_permissions(ACC_A, false, true).await?;
    assert!(!named_claim_allowed(&f, conversation_id, "go_start").await?);
    let conversations_before = count(
        &f.pool,
        "select count(*) from conversations where owner_id=$1",
        f.owner(),
    )
    .await?;
    let second = due_and_tick(&f, id, base + TimeDelta::seconds(30)).await?;
    let (state, detail) = wait_settled(&f.pool, second).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from conversations where owner_id=$1",
            f.owner()
        )
        .await?,
        conversations_before
    );
    Ok(())
}

#[tokio::test]
async fn one_shot_approval_cannot_authorize_recurring_schedule_action() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let id = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        true,
    )
    .await?;
    let choice = f.choice_for(ACC_A).await?;
    {
        let mut tx = crate::db::begin(&f.pool).await?;
        let request = ExplicitApprovalRequest {
            requester_conversation_id: f.seed.conversation_id,
            operation_key: "schedule-recurring".into(),
            target_conversation_id: None,
        };
        let approval = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            f.owner(),
            &request,
            &choice,
            Utc::now(),
        )
        .await?;
        let granted = go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            f.owner(),
            approval.approval_id,
            true,
            Utc::now(),
        )
        .await?;
        assert_eq!(granted.state, "granted");
        tx.commit().await?;
    }
    let before = count(
        &f.pool,
        "select count(*) from conversations where owner_id=$1",
        f.owner(),
    )
    .await?;
    let run_id = due_and_tick(&f, id, Utc::now() - TimeDelta::seconds(30)).await?;
    let (state, detail) = wait_settled(&f.pool, run_id).await;
    assert_ne!(state, "started", "{detail}");
    let after = count(
        &f.pool,
        "select count(*) from conversations where owner_id=$1",
        f.owner(),
    )
    .await?;
    assert_eq!(after, before);
    let approval_state: String = sqlx::query_scalar(
        "select state from go_explicit_approvals where owner_id=$1 and operation_key='schedule-recurring'",
    )
    .bind(f.owner())
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(approval_state, "granted", "approval must remain unused");
    Ok(())
}

#[tokio::test]
async fn omitted_intent_stays_legacy_and_does_not_become_auto() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let id = create(
        &f,
        ScheduleTarget::ExistingSession {
            conversation_id: f.seed.conversation_id,
        },
        ScheduleGoIntent::Absent,
        false,
    )
    .await?;
    let run_id = due_and_tick(&f, id, Utc::now() - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, run_id, "started").await;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, 1);
    let bindings: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where conversation_id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(bindings, 0);
    let policies: i64 =
        sqlx::query_scalar("select count(*) from go_command_policies where conversation_id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(policies, 0);
    Ok(())
}

#[tokio::test]
async fn pinned_existing_chat_refuses_another_account_and_keeps_original() -> TestResult {
    let f = fixture(&[ACC_A, ACC_B], &[(ACC_A, 20), (ACC_B, 20)]).await?;
    f.save_permissions(ACC_A, true, true).await?;
    f.save_permissions(ACC_B, true, true).await?;
    let first_schedule = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let base = Utc::now();
    let first_run = due_and_tick(&f, first_schedule, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, first_run, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first_run)
            .fetch_one(&f.pool)
            .await?;
    let changed = create_with_go_intent(
        &f.pool,
        f.owner(),
        &format!("schedule-go-{}", Uuid::now_v7()),
        new_schedule(ScheduleTarget::ExistingSession { conversation_id }),
        ScheduleGoIntent::Explicit(ACC_B.into()),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await;
    assert!(matches!(
        changed,
        Err(ScheduleError::Invalid("pinned_account_mismatch"))
    ));
    let account: String =
        sqlx::query_scalar("select account from go_chat_bindings where conversation_id=$1")
            .bind(conversation_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(account, ACC_A);
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, 1);
    // Продолжение по расписанию с тем же сохранённым аккаунтом идёт в тот же чат.
    let same = create(
        &f,
        ScheduleTarget::ExistingSession { conversation_id },
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let same_run = due_and_tick(&f, same, base + TimeDelta::seconds(40)).await?;
    wait_state(&f.pool, same_run, "started").await;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, 2);
    let account: String = sqlx::query_scalar(
        "select b.account from go_command_bindings b
           join inputs i on i.command_id=b.command_id
          where i.conversation_id=$1 and b.kind='go_input'
          order by i.input_seq desc limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(account, ACC_A);
    let policy: (String, String, String, Option<Uuid>) = sqlx::query_as(
        "select p.actor,p.origin,p.intent,p.approval_id
           from go_command_policies p
           join inputs i on i.command_id=p.command_id
          where i.conversation_id=$1 order by i.input_seq desc limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        policy,
        ("owner".into(), "schedule".into(), "explicit".into(), None)
    );
    Ok(())
}

async fn insert_schedule_shape(
    pool: &PgPool,
    owner: Uuid,
    intent: Option<&str>,
    account: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at,
                               go_intent,go_account)
         values($1,$2,'Проверка','0 9 * * *','Europe/Moscow','{}'::jsonb,'текст',
                clock_timestamp() + interval '1 day', $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(intent)
    .bind(account)
    .execute(pool)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn migration_go_intent_check_rejects_null_shapes_and_keeps_valid() -> TestResult {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    for (intent, account) in [
        (None, None),
        (Some("explicit"), Some("go-a")),
        (Some("auto"), None),
    ] {
        insert_schedule_shape(&pool, seed.owner_id, intent, account)
            .await
            .unwrap_or_else(|error| panic!("valid shape {intent:?}/{account:?}: {error}"));
    }
    for (intent, account) in [
        (Some("explicit"), None),
        (None, Some("go-a")),
        (Some("auto"), Some("go-a")),
        (Some("bogus"), None),
        (Some("bogus"), Some("go-a")),
        (Some("explicit"), Some("")),
        (Some("explicit"), Some("Bad!")),
    ] {
        let error = insert_schedule_shape(&pool, seed.owner_id, intent, account)
            .await
            .expect_err(&format!("invalid shape accepted: {intent:?}/{account:?}"));
        let error = error.as_database_error().expect("database check error");
        assert!(
            error.is_check_violation(),
            "{intent:?}/{account:?}: {error}"
        );
        assert_eq!(error.constraint(), Some("schedules_go_intent_shape"));
    }
    Ok(())
}

#[tokio::test]
async fn closed_shared_authority_blocks_schedule_without_leaking_work() -> TestResult {
    let f = fixture_closed(&[ACC_A], &[(ACC_A, 20)]).await?;
    let id = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let run_id = due_and_tick(&f, id, Utc::now() - TimeDelta::seconds(30)).await?;
    let (state, detail) = wait_settled(&f.pool, run_id).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from conversations where owner_id=$1",
            f.owner()
        )
        .await?,
        1
    );
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from inputs where owner_id=$1",
            f.owner()
        )
        .await?,
        0
    );
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from go_chat_bindings where owner_id=$1",
            f.owner()
        )
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn nondefault_authority_pricing_is_honored_for_scheduled_named_chat() -> TestResult {
    let f = fixture_models(&[ACC_A], &[MODEL_FREE], &[(ACC_A, 20)]).await?;
    let schedule = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let run_id = due_and_tick(&f, schedule, Utc::now() - TimeDelta::seconds(30)).await?;
    let detail = wait_state(&f.pool, run_id, "started").await;
    assert_eq!(detail["go"]["pricing"], "free");
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(run_id)
            .fetch_one(&f.pool)
            .await?;
    let pricing: String = sqlx::query_scalar(
        "select b.pricing from go_command_bindings b
           join inputs i on i.command_id=b.command_id
          where i.conversation_id=$1 and b.kind='go_input'
          order by i.input_seq desc limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(pricing, "free");
    let billing: String =
        sqlx::query_scalar("select billing from quota_turn_assignments where conversation_id=$1")
            .bind(conversation_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(billing, "free");
    Ok(())
}

#[tokio::test]
async fn pending_settings_block_existing_named_schedule_before_work() -> TestResult {
    let f = fixture_models(&[ACC_A], &[MODEL_FREE, MODEL_PAID], &[(ACC_A, 20)]).await?;
    let first_schedule = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let base = Utc::now();
    let first_run = due_and_tick(&f, first_schedule, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, first_run, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first_run)
            .fetch_one(&f.pool)
            .await?;
    let current_model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(conversation_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(current_model, MODEL_FREE);
    // Неподтверждённая заявка на платную модель и отвергнутый ввод не должны
    // расходоваться расписанием: оно останавливается до выдачи.
    let rejected_command = Uuid::now_v7();
    let rejected_input = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt)
         values($1,$2,$3,'go_input',$4,'completed',0)",
    )
    .bind(rejected_command)
    .bind(f.machine())
    .bind(conversation_id)
    .bind(json!({"settings":{"model":MODEL_PAID,"effort":"high"}}))
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,
                            command_id,received_at)
         values($1,$2,$3,999,$4,'[]'::jsonb,'rejected',$5,clock_timestamp())",
    )
    .bind(rejected_input)
    .bind(conversation_id)
    .bind(f.owner())
    .bind(format!("rejected-{rejected_input}"))
    .bind(rejected_command)
    .execute(&f.pool)
    .await?;
    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(conversation_id)
        .bind(json!({"model":MODEL_PAID}))
        .execute(&f.pool)
        .await?;
    let existing = create(
        &f,
        ScheduleTarget::ExistingSession { conversation_id },
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let pending_run = due_and_tick(&f, existing, base + TimeDelta::seconds(20)).await?;
    let (state, detail) = wait_settled(&f.pool, pending_run).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(detail["reason"], "pending_settings_unresolved", "{detail}");
    let after: (String, Value) =
        sqlx::query_as("select model,pending_settings from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(after.0, MODEL_FREE);
    assert_eq!(after.1, json!({"model":MODEL_PAID}));
    let queued_or_accepted: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed','accepted')",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(queued_or_accepted, 1);

    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(conversation_id)
        .bind(json!({"effort":"high"}))
        .execute(&f.pool)
        .await?;
    let effort_run = due_and_tick(&f, existing, base + TimeDelta::seconds(40)).await?;
    let (state, detail) = wait_settled(&f.pool, effort_run).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(detail["reason"], "pending_settings_unresolved", "{detail}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed','accepted')",
        )
        .bind(conversation_id)
        .fetch_one(&f.pool)
        .await?,
        1
    );

    sqlx::query("update conversations set pending_settings='{}'::jsonb where id=$1")
        .bind(conversation_id)
        .execute(&f.pool)
        .await?;
    let clean_run = due_and_tick(&f, existing, base + TimeDelta::seconds(60)).await?;
    wait_state(&f.pool, clean_run, "started").await;
    let latest_model: String = sqlx::query_scalar(
        "select b.model from go_command_bindings b
           join inputs i on i.command_id=b.command_id
          where i.conversation_id=$1 and b.kind='go_input'
          order by i.input_seq desc limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(latest_model, MODEL_FREE);
    Ok(())
}

async fn insert_rejected_policy(f: &Fixture, conversation_id: Uuid, intent: &str) -> TestResult {
    let command = Uuid::now_v7();
    let input = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt)
         values($1,$2,$3,'go_input','{}'::jsonb,'completed',0)",
    )
    .bind(command)
    .bind(f.machine())
    .bind(conversation_id)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,
                            command_id,received_at)
         values($1,$2,$3,999,$4,'[]'::jsonb,'rejected',$5,clock_timestamp())",
    )
    .bind(input)
    .bind(conversation_id)
    .bind(f.owner())
    .bind(format!("rejected-{input}"))
    .bind(command)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "insert into go_command_policies
           (command_id,owner_id,conversation_id,actor,origin,intent,approval_id,created_at)
         values($1,$2,$3,'owner','schedule',$4,null,clock_timestamp() + interval '1 hour')",
    )
    .bind(command)
    .bind(f.owner())
    .bind(conversation_id)
    .bind(intent)
    .execute(&f.pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn existing_named_schedule_uses_accepted_policy_never_rejected_auto() -> TestResult {
    let f = fixture_models(&[ACC_A], &[MODEL_FREE, MODEL_PAID], &[(ACC_A, 20)]).await?;
    let base = Utc::now();
    let first = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let first_run = due_and_tick(&f, first, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, first_run, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first_run)
            .fetch_one(&f.pool)
            .await?;
    let initial_input: Uuid = sqlx::query_scalar("select input_id from schedule_runs where id=$1")
        .bind(first_run)
        .fetch_one(&f.pool)
        .await?;
    sqlx::query("update inputs set state='accepted' where id=$1")
        .bind(initial_input)
        .execute(&f.pool)
        .await?;
    insert_rejected_policy(&f, conversation_id, "auto").await?;
    let existing = create(
        &f,
        ScheduleTarget::ExistingSession { conversation_id },
        ScheduleGoIntent::Absent,
        false,
    )
    .await?;
    let accepted_run = due_and_tick(&f, existing, base + TimeDelta::seconds(20)).await?;
    wait_state(&f.pool, accepted_run, "started").await;
    let new_input: Uuid = sqlx::query_scalar("select input_id from schedule_runs where id=$1")
        .bind(accepted_run)
        .fetch_one(&f.pool)
        .await?;
    let intent: String = sqlx::query_scalar(
        "select p.intent from go_command_policies p
           join inputs i on i.command_id=p.command_id
          where i.id=$1",
    )
    .bind(new_input)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(intent, "explicit", "rejected newer Auto must not win");

    // Без принятой команды отвергнутая Auto не становится молчаливым выбором:
    // расписание останавливается до создания ввода.
    let second = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let second_run = due_and_tick(&f, second, base + TimeDelta::seconds(40)).await?;
    wait_state(&f.pool, second_run, "started").await;
    let no_evidence_conversation: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(second_run)
            .fetch_one(&f.pool)
            .await?;
    insert_rejected_policy(&f, no_evidence_conversation, "auto").await?;
    let inputs_before: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed','accepted')",
    )
    .bind(no_evidence_conversation)
    .fetch_one(&f.pool)
    .await?;
    let no_evidence = create(
        &f,
        ScheduleTarget::ExistingSession {
            conversation_id: no_evidence_conversation,
        },
        ScheduleGoIntent::Absent,
        false,
    )
    .await?;
    let failed_run = due_and_tick(&f, no_evidence, base + TimeDelta::seconds(60)).await?;
    let (state, detail) = wait_settled(&f.pool, failed_run).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(detail["reason"], "go_intent_missing", "{detail}");
    let inputs_after: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed','accepted')",
    )
    .bind(no_evidence_conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(inputs_after, inputs_before);
    Ok(())
}

#[tokio::test]
async fn stopped_and_live_existing_named_chat_continuations_are_claimed_with_shared_authority()
-> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let base = Utc::now();
    let first = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let first_run = due_and_tick(&f, first, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, first_run, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first_run)
            .fetch_one(&f.pool)
            .await?;
    // Живое исполнение: продолжение не создаёт второй старт.
    let live_schedule = create(
        &f,
        ScheduleTarget::ExistingSession { conversation_id },
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let live_run = due_and_tick(&f, live_schedule, base + TimeDelta::seconds(20)).await?;
    wait_state(&f.pool, live_run, "started").await;
    let executions = |f: &Fixture| {
        let pool = f.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("select count(*) from executions where conversation_id=$1")
                .bind(conversation_id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let starts = |f: &Fixture| {
        let pool = f.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from commands where conversation_id=$1 and kind='go_start'",
            )
            .bind(conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(executions(&f).await, 1);
    assert_eq!(starts(&f).await, 1);
    // Остановленный чат получает новый именованный старт в том же профиле.
    sqlx::query("update executions set state='stopped' where conversation_id=$1")
        .bind(conversation_id)
        .execute(&f.pool)
        .await?;
    let stopped_schedule = create(
        &f,
        ScheduleTarget::ExistingSession { conversation_id },
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let stopped_run = due_and_tick(&f, stopped_schedule, base + TimeDelta::seconds(40)).await?;
    wait_state(&f.pool, stopped_run, "started").await;
    assert_eq!(executions(&f).await, 2);
    assert_eq!(starts(&f).await, 2);
    let latest_start = latest_command_row(&f.pool, conversation_id, "go_start").await?;
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    let claimed = crate::outbox::claim_for_send_for_named_context(
        &f.pool,
        &latest_start,
        &capabilities,
        f.named_context(),
    )
    .await?;
    assert!(
        claimed.is_some(),
        "actual outbox claim must accept the schedule start under shared authority"
    );
    let policy: (String, String, String, Option<Uuid>) = sqlx::query_as(
        "select actor,origin,intent,approval_id from go_command_policies where command_id=$1",
    )
    .bind(latest_start.id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        policy,
        ("owner".into(), "schedule".into(), "explicit".into(), None)
    );
    Ok(())
}

#[tokio::test]
async fn heterogeneous_route_does_not_widen_or_fall_back_to_legacy() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    sqlx::query(
        "insert into machine_harnesses
           (machine_id,harness,provider,title,settings_midsession,permission_modes,
            models,settings_midsession_effort,account)
         values($1,'claude_code','claude','Claude',true,
                '[\"bypass\",\"owner\",\"ask\",\"read_only\"]'::jsonb,$2,true,'owner')
         on conflict (machine_id,harness) do update set
           provider=excluded.provider, permission_modes=excluded.permission_modes,
           models=excluded.models, account='owner'",
    )
    .bind(f.machine())
    .bind(json!([{
        "id": "opus",
        "title": "Opus",
        "efforts": ["medium", "high"],
        "images": false,
        "context_window": 100000,
        "free": false
    }]))
    .execute(&f.pool)
    .await?;
    sqlx::query("update owners set spawn_whitelist=$2::jsonb where id=$1")
        .bind(f.owner())
        .bind(json!([
            {"harness": "claude_code", "model": "opus"},
            {"harness": "opencode", "model": MODEL_PAID}
        ]))
        .execute(&f.pool)
        .await?;
    f.set_policy(vec![
        candidate("claude_code", "opus"),
        candidate("opencode", MODEL_PAID),
    ])
    .await?;
    let base = Utc::now();
    let ok_schedule = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let ok_run = due_and_tick(&f, ok_schedule, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, ok_run, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(ok_run)
            .fetch_one(&f.pool)
            .await?;
    let (harness, account): (String, String) = sqlx::query_as(
        "select c.harness, b.account from conversations c
           join go_chat_bindings b on b.conversation_id=c.id
          where c.id=$1",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(harness, "opencode");
    assert_eq!(account, ACC_A);
    let before = count(
        &f.pool,
        "select count(*) from conversations where owner_id=$1",
        f.owner(),
    )
    .await?;

    // Недоступный явный аккаунт не расширяет выбор до claude_code по старому пути.
    let unavailable = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_B.into()),
        false,
    )
    .await?;
    let failed_run = due_and_tick(&f, unavailable, base + TimeDelta::seconds(20)).await?;
    let (state, detail) = wait_settled(&f.pool, failed_run).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from conversations where owner_id=$1",
            f.owner()
        )
        .await?,
        before
    );
    Ok(())
}

#[tokio::test]
async fn save_rejects_unsupported_named_go_targets_without_waiting_for_fire() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let reason = |result: Result<Schedule, ScheduleError>| match result {
        Err(ScheduleError::Invalid(reason)) => reason,
        other => panic!("expected invalid target, got {other:?}"),
    };
    let executor_target = ScheduleTarget::NewSession {
        machine_id: f.machine(),
        workdir: "/tmp/w".into(),
        route: None,
        executor: Some(ExplicitExecutor {
            harness: "opencode".into(),
            model: MODEL_PAID.into(),
            effort: "medium".into(),
        }),
        preset: None,
        permission_mode: Some("ask".into()),
        group_id: None,
    };
    let executor = create_with_go_intent(
        &f.pool,
        f.owner(),
        &format!("schedule-go-{}", Uuid::now_v7()),
        new_schedule(executor_target.clone()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await;
    assert_eq!(reason(executor), "go_intent_requires_route");
    let report = create_with_go_intent(
        &f.pool,
        f.owner(),
        &format!("schedule-go-{}", Uuid::now_v7()),
        new_schedule(ScheduleTarget::SessionReport {
            conversation_id: f.seed.conversation_id,
        }),
        ScheduleGoIntent::Auto,
        Utc::now(),
        Uuid::now_v7(),
    )
    .await;
    assert_eq!(reason(report), "named_report_unsupported");
    let legacy_existing = create_with_go_intent(
        &f.pool,
        f.owner(),
        &format!("schedule-go-{}", Uuid::now_v7()),
        new_schedule(ScheduleTarget::ExistingSession {
            conversation_id: f.seed.conversation_id,
        }),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await;
    assert_eq!(reason(legacy_existing), "named_chat_required");

    let legacy = create_with_go_intent(
        &f.pool,
        f.owner(),
        &format!("schedule-go-{}", Uuid::now_v7()),
        new_schedule(executor_target),
        ScheduleGoIntent::Absent,
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    let update = update_with_go_intent(
        &f.pool,
        f.owner(),
        ScheduleUpdateRequest {
            key: &format!("schedule-go-{}", Uuid::now_v7()),
            id: legacy.id,
            patch: PatchSchedule {
                base_revision: legacy.revision,
                name: Some("Проверка".into()),
                cron: None,
                timezone: None,
                target: None,
                prompt: None,
                precheck: None,
                precheck_timeout_seconds: None,
                catch_up_minutes: None,
                overlap: None,
                title_template: None,
            },
            go_intent: Some(ScheduleGoIntent::Explicit(ACC_A.into())),
            now: Utc::now(),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await;
    assert_eq!(reason(update), "go_intent_requires_route");
    Ok(())
}

#[tokio::test]
async fn schedule_freshness_uses_hub_start_and_keeps_reserved_windows() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let base = Utc::now();
    let first = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    let first_run = due_and_tick(&f, first, base - TimeDelta::seconds(30)).await?;
    wait_state(&f.pool, first_run, "started").await;
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first_run)
            .fetch_one(&f.pool)
            .await?;
    let queued = |f: &Fixture| {
        let pool = f.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed','accepted')",
            )
            .bind(conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let existing = create(
        &f,
        ScheduleTarget::ExistingSession { conversation_id },
        ScheduleGoIntent::Explicit(ACC_A.into()),
        false,
    )
    .await?;
    // Старый старт опроса при свежей выборке воркера не делает красное окно свежим:
    // расписание не пропускает его как red_window, а жёсткая проверка снимка отказывает.
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at=clock_timestamp() - interval '2 hours',
                worker_fetched_at=clock_timestamp(),
                hub_received_at=clock_timestamp(),
                rolling_percent=99, weekly_percent=99,
                rolling_resets_at=clock_timestamp() + interval '1 hour',
                weekly_resets_at=clock_timestamp() + interval '1 hour'
          where owner_id=$1 and account=$2",
    )
    .bind(f.owner())
    .bind(ACC_A)
    .execute(&f.pool)
    .await?;
    let stale_start = due_and_tick(&f, existing, base + TimeDelta::seconds(20)).await?;
    let (state, detail) = wait_settled(&f.pool, stale_start).await;
    assert_ne!(state, "started", "{detail}");
    assert_ne!(detail["reason"], "red_window", "{detail}");
    assert_eq!(queued(&f).await, 1);

    // Свежий старт опроса при старой выборке воркера — красное окно по часам хаба.
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at=clock_timestamp() - interval '1 minute',
                worker_fetched_at=clock_timestamp() - interval '2 days',
                hub_received_at=clock_timestamp(),
                rolling_percent=99, weekly_percent=99,
                rolling_resets_at=clock_timestamp() + interval '1 hour',
                weekly_resets_at=clock_timestamp() + interval '1 hour'
          where owner_id=$1 and account=$2",
    )
    .bind(f.owner())
    .bind(ACC_A)
    .execute(&f.pool)
    .await?;
    let fresh_start = due_and_tick(&f, existing, base + TimeDelta::seconds(40)).await?;
    let detail = wait_state(&f.pool, fresh_start, "skipped_limits").await;
    assert_eq!(detail["reason"], "red_window", "{detail}");
    assert_eq!(queued(&f).await, 1);
    Ok(())
}

#[tokio::test]
async fn mixed_accounts_auto_uses_hub_clock_and_nondefault_limit_settings() -> TestResult {
    let f = fixture_models(
        &[ACC_A, ACC_B],
        &[MODEL_FREE],
        &[(ACC_A, 20), (ACC_B, 20)],
    )
    .await?;
    f.save_permissions(ACC_A, true, false).await?;
    f.save_permissions(ACC_B, true, false).await?;
    {
        let mut conn = f.pool.acquire().await?;
        crate::limit_settings::replace(
            &mut conn,
            f.owner(),
            Some(crate::limit_settings::LimitSettings {
                warn_remaining_pct: 25,
                danger_remaining_pct: 20,
                reserve_remaining_pct: 99,
            }),
        )
        .await?;
    }
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at=clock_timestamp() - interval '1 minute',
                worker_fetched_at=clock_timestamp() - interval '2 days',
                hub_received_at=clock_timestamp(),
                rolling_percent=90, weekly_percent=90,
                rolling_resets_at=clock_timestamp() + interval '1 hour',
                weekly_resets_at=clock_timestamp() + interval '1 hour'
          where owner_id=$1 and account=$2",
    )
    .bind(f.owner())
    .bind(ACC_A)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at=clock_timestamp() - interval '1 minute',
                worker_fetched_at=clock_timestamp() - interval '1 minute',
                hub_received_at=clock_timestamp(),
                rolling_percent=5, weekly_percent=5,
                rolling_resets_at=clock_timestamp() + interval '1 hour',
                weekly_resets_at=clock_timestamp() + interval '1 hour'
          where owner_id=$1 and account=$2",
    )
    .bind(f.owner())
    .bind(ACC_B)
    .execute(&f.pool)
    .await?;
    let schedule = create(
        &f,
        new_chat_target(f.machine()),
        ScheduleGoIntent::Auto,
        false,
    )
    .await?;
    let run_id = due_and_tick(&f, schedule, Utc::now() - TimeDelta::seconds(30)).await?;
    let detail = wait_state(&f.pool, run_id, "started").await;
    assert_eq!(detail["go"]["account"], ACC_B, "{detail}");
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(run_id)
            .fetch_one(&f.pool)
            .await?;
    let account: String =
        sqlx::query_scalar("select account from go_chat_bindings where conversation_id=$1")
            .bind(conversation_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(account, ACC_B);
    Ok(())
}
