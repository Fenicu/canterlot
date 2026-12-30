use super::*;

use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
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
        go_intent: None,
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
    registry: Registry,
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

    async fn http_client(&self) -> (crate::testkit::TestClient, tempfile::TempDir) {
        let (mut deps, dir) = crate::testkit::test_app_deps(
            self.pool.clone(),
            crate::testkit::test_http_config(),
            None,
        )
        .await;
        deps.scheduler = self.scheduler.clone();
        deps.registry = self.registry.clone();
        let state = crate::http::AppState::new(deps);
        (
            crate::testkit::TestClient::in_process(crate::http::router(state)).as_owner(),
            dir,
        )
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

/// Синтетическая готовая именованная пара и права владельца через штатные швы.
async fn prepare_agent_schedule_target(f: &Fixture) -> TestResult {
    sqlx::query(
        "update machines
            set capabilities=array['pilot_v1','memory_scope_v1'],
                memory_work_roots='[\"/tmp\"]'::jsonb,
                availability='available'
          where id=$1",
    )
    .bind(f.machine())
    .execute(&f.pool)
    .await?;
    Ok(())
}

fn agent_schedule_after(f: &Fixture, intent: Option<Value>) -> Value {
    let mut body = json!({
        "name": "MCP Go-проверка",
        "enabled": true,
        "cron": "0 9 * * *",
        "timezone": "Europe/Moscow",
        "target": {
            "kind": "new_session",
            "machine_id": f.machine(),
            "workdir": "/tmp/w",
            "route": {"task_type": TASK},
            "permission_mode": "ask"
        },
        "prompt": "посмотреть коммиты"
    });
    if let Some(intent) = intent {
        body["go_intent"] = intent;
    }
    body
}

fn agent_schedule_with_target(f: &Fixture, target: Value, intent: Option<Value>) -> Value {
    let mut body = agent_schedule_after(f, intent);
    body["target"] = target;
    body
}

struct McpHarness {
    context: crate::session_tools::ToolContext,
    caller: crate::session_tools::Caller,
    client: crate::testkit::TestClient,
    pool: PgPool,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn mcp_harness(&self) -> McpHarness {
        let execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
        )
        .bind(execution)
        .bind(self.seed.conversation_id)
        .execute(&self.pool)
        .await
        .expect("seed MCP execution");
        let context = crate::session_tools::ToolContext {
            pool: self.pool.clone(),
            config: Arc::new(crate::config::SessionToolsConfig::default()),
            memory: Default::default(),
            limits: Arc::new(LimitsConfig::default()),
            settle: Default::default(),
            alarms_enabled: true,
            nudge_enabled: true,
            routing_enabled: true,
            routing_stale: Duration::from_secs(1800),
            routing_queue_horizon: Duration::from_secs(6 * 3600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: None,
            registry: self.registry.clone(),
            shutdown: tokio_util::sync::CancellationToken::new(),
        };
        let caller = crate::session_tools::Caller {
            owner_id: self.owner(),
            conversation_id: self.seed.conversation_id,
            execution_id: execution,
            machine_id: self.machine(),
            call_id: Uuid::now_v7(),
        };
        let (client, dir) = self.http_client().await;
        McpHarness {
            context,
            caller,
            client,
            pool: self.pool.clone(),
            _dir: dir,
        }
    }
}

impl McpHarness {
    async fn propose(
        &self,
        after: Value,
        schedule_id: Option<Uuid>,
        base_revision: i64,
    ) -> Result<Value, crate::session_tools::ToolError> {
        let mut args = json!({
            "setting": "schedule",
            "after": after,
            "reason": "нужно по ночам",
            "base_revision": base_revision,
        });
        if let Some(id) = schedule_id {
            args["schedule_id"] = json!(id);
        }
        crate::session_tools::call(&self.context, &self.caller, "settings.propose", args).await
    }

    async fn open_card(
        &self,
        after: Value,
        schedule_id: Option<Uuid>,
        base_revision: i64,
    ) -> (Uuid, Value) {
        let answer = self
            .propose(after, schedule_id, base_revision)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "settings.propose refused: {} / {}",
                    error.code.as_str(),
                    error.message
                )
            });
        assert_eq!(answer["status"], "pending_approval", "{answer}");
        let request: Uuid = serde_json::from_value(answer["request_id"].clone()).unwrap();
        let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
            .bind(request)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        (request, payload)
    }

    async fn run_job(&self, action: &str) {
        let row: Option<(Uuid, Value)> = sqlx::query_as(
            "select id,payload from scheduled_jobs where kind='session_task' and state='pending'
               and payload->>'action'=$1 order by id limit 1",
        )
        .bind(action)
        .fetch_optional(&self.pool)
        .await
        .unwrap();
        let Some((id, payload)) = row else {
            panic!("no pending {action} job");
        };
        let now = Utc::now();
        let job = crate::scheduler::ClaimedJob {
            id,
            kind: crate::scheduler::JobKind::SessionTask,
            owner_id: self.caller.owner_id,
            conversation_id: Some(self.caller.conversation_id),
            run_at: now,
            payload,
            attempts: 0,
        };
        let mut tx = crate::db::begin(&self.pool).await.unwrap();
        let outcome = crate::session_tools::jobs::run_in_tx_with_cloud(
            &mut tx,
            &job,
            now,
            Uuid::now_v7(),
            Some(&self.context.registry),
            &self.context.settle,
            &crate::activity::Thresholds::from(&crate::config::ActivityConfig::default()),
            None,
            None,
            None,
            &self.context.limits,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        let _ = outcome;
        tx.commit().await.unwrap();
    }

    async fn allow_card(&self, request: Uuid) {
        let response = self
            .client
            .send(
                Method::POST,
                &format!(
                    "/api/v1/conversations/{}/requests/{request}/decision",
                    self.caller.conversation_id
                ),
                Some(&format!("mcp-allow-{request}")),
                Some(json!({"kind":"permission","behavior":"allow","message":null})),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            200,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        self.run_job("settings_change").await;
        self.run_job("note").await;
        sqlx::query(
            "delete from scheduled_jobs
              where payload->>'action' in ('settings_change','note')
                and conversation_id=$1",
        )
        .bind(self.caller.conversation_id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn request_state(&self, request: Uuid) -> String {
        sqlx::query_scalar("select state from requests where id=$1")
            .bind(request)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

async fn owned_counts(f: &Fixture) -> TestResult2<(i64, i64, i64, i64, i64)> {
    let owner = f.owner();
    let conversations: i64 =
        sqlx::query_scalar("select count(*) from conversations where owner_id=$1")
            .bind(owner)
            .fetch_one(&f.pool)
            .await?;
    let bindings: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where owner_id=$1")
            .bind(owner)
            .fetch_one(&f.pool)
            .await?;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where owner_id=$1")
        .bind(owner)
        .fetch_one(&f.pool)
        .await?;
    let commands: i64 = sqlx::query_scalar(
        "select count(*) from commands c join conversations v on v.id=c.conversation_id
          where v.owner_id=$1",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await?;
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where owner_id=$1")
            .bind(owner)
            .fetch_one(&f.pool)
            .await?;
    Ok((conversations, bindings, inputs, commands, assignments))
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
    let session = testkit::fake_session(
        &registry,
        seed.machine_id,
        &["pilot_v1", "instructions_v1"],
        true,
    );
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
        registry,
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
        native_auto_revision: None,
        go_intent: None,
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
        native_auto_revision: None,
        go_intent: None,
    };
    update_in_tx_with_go_intent(
        &mut conn,
        f.owner(),
        UpdateScheduleWrite {
            id,
            patch,
            enabled: None,
            go_intent: None,
            now: Utc::now(),
            correlation_id: Uuid::now_v7(),
        },
        None,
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
                native_auto_revision: None,
                go_intent: None,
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
    let f = fixture_models(&[ACC_A, ACC_B], &[MODEL_FREE], &[(ACC_A, 20), (ACC_B, 20)]).await?;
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

fn http_schedule_json(machine: Uuid, intent: Option<Value>) -> Value {
    let mut body = json!({
        "name": "HTTP-проверка Go",
        "cron": "0 9 * * *",
        "timezone": "Europe/Moscow",
        "target": {
            "kind": "new_session",
            "machine_id": machine,
            "workdir": "/tmp/w",
            "route": {"task_type": TASK},
            "permission_mode": "ask"
        },
        "prompt": "посмотреть коммиты"
    });
    if let Some(intent) = intent {
        body["go_intent"] = intent;
    }
    body
}

async fn send_json(
    client: &crate::testkit::TestClient,
    method: Method,
    path: &str,
    key: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let response = client.send(method, path, Some(key), body).await;
    (response.status.as_u16(), response.json())
}

#[tokio::test]
async fn http_go_intent_transport_reaches_fire_and_keeps_target_rules() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let (client, _dir) = f.http_client().await;
    let base = Utc::now();

    // Явный выбор через HTTP сохраняется и доходит до реального размещения.
    let (code, created) = send_json(
        &client,
        Method::POST,
        "/api/v1/schedules",
        "http-go-explicit",
        Some(http_schedule_json(
            f.machine(),
            Some(json!({"kind": "explicit", "account": ACC_A})),
        )),
    )
    .await;
    assert_eq!(code, 200, "{created}");
    assert_eq!(
        created["go_intent"],
        json!({"kind": "explicit", "account": ACC_A})
    );
    assert_eq!(created["go_account"], ACC_A);
    let id: Uuid = serde_json::from_value(created["id"].clone())?;
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(stored, (Some("explicit".into()), Some(ACC_A.into())));

    let (code, list) = send_json(&client, Method::GET, "/api/v1/schedules", "unused", None).await;
    assert_eq!(code, 200);
    assert_eq!(list[0]["go_intent"], created["go_intent"]);
    assert_eq!(list[0]["go_account"], ACC_A);
    let (code, detail) = send_json(
        &client,
        Method::GET,
        &format!("/api/v1/schedules/{id}"),
        "unused",
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(detail["go_intent"], created["go_intent"]);

    // Старый клиент не передаёт go_intent: пустое поле остаётся прежним путём, не Авто.
    let mut legacy_body = http_schedule_json(f.machine(), None);
    legacy_body["name"] = json!("Старый клиент");
    let (code, legacy) = send_json(
        &client,
        Method::POST,
        "/api/v1/schedules",
        "http-go-legacy",
        Some(legacy_body),
    )
    .await;
    assert_eq!(code, 200, "{legacy}");
    assert_eq!(legacy["go_intent"], Value::Null);
    assert_eq!(legacy["go_account"], Value::Null);
    let legacy_id: Uuid = serde_json::from_value(legacy["id"].clone())?;
    let legacy_stored: (Option<String>, Option<String>) =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(legacy_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(legacy_stored, (None, None));

    // PATCH без поля сохраняет выбор; явный null очищает; Авто не выдаёт выбранный аккаунт.
    let (code, patched) = send_json(
        &client,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-go-keep",
        Some(json!({"base_revision": 1, "name": "Имя без смены аккаунта"})),
    )
    .await;
    assert_eq!(code, 200, "{patched}");
    assert_eq!(
        patched["go_intent"],
        json!({"kind": "explicit", "account": ACC_A})
    );
    let (code, cleared) = send_json(
        &client,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-go-clear",
        Some(json!({"base_revision": 2, "go_intent": null})),
    )
    .await;
    assert_eq!(code, 200, "{cleared}");
    assert_eq!(cleared["go_intent"], Value::Null);
    assert_eq!(cleared["go_account"], Value::Null);
    let (code, auto) = send_json(
        &client,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-go-auto",
        Some(json!({"base_revision": 3, "go_intent": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(code, 200, "{auto}");
    assert_eq!(auto["go_intent"], json!({"kind": "auto"}));
    assert_eq!(auto["go_account"], Value::Null);
    let (code, replay) = send_json(
        &client,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-go-auto",
        Some(json!({"base_revision": 3, "go_intent": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(code, 200, "{replay}");
    assert_eq!(replay["revision"], auto["revision"]);
    let (code, changed_replay) = send_json(
        &client,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-go-auto",
        Some(json!({"base_revision": 3, "go_intent": {"kind": "auto"}, "name": "другой запрос"})),
    )
    .await;
    assert_eq!(code, 409, "{changed_replay}");
    let (code, stale) = send_json(
        &client,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-go-stale",
        Some(json!({"base_revision": 3, "name": "устаревшее имя"})),
    )
    .await;
    assert_eq!(code, 409, "{stale}");

    // Пауза и возобновление сохраняют намерение и не меняют аккаунт.
    let revision = auto["revision"].as_i64().unwrap();
    let (code, paused) = send_json(
        &client,
        Method::POST,
        &format!("/api/v1/schedules/{id}/pause"),
        "http-go-pause",
        Some(json!({"base_revision": revision})),
    )
    .await;
    assert_eq!(code, 200, "{paused}");
    assert_eq!(paused["go_intent"], json!({"kind": "auto"}));
    let (code, resumed) = send_json(
        &client,
        Method::POST,
        &format!("/api/v1/schedules/{id}/resume"),
        "http-go-resume",
        Some(json!({"base_revision": revision + 1})),
    )
    .await;
    assert_eq!(code, 200, "{resumed}");
    assert_eq!(resumed["go_intent"], json!({"kind": "auto"}));

    // Авто выбирает разрешённую пару на реальном запуске.
    f.save_permissions(ACC_A, true, false).await?;
    let auto_id = id;
    let auto_run = due_and_tick(&f, auto_id, base - TimeDelta::seconds(30)).await?;
    let (auto_state, auto_detail) = wait_settled(&f.pool, auto_run).await;
    assert_eq!(auto_state, "started", "{auto_detail}");
    assert_eq!(auto_detail["go"]["account"], ACC_A, "{auto_detail}");
    let auto_conversation: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(auto_run)
            .fetch_one(&f.pool)
            .await?;
    let policy: (String, String, String) = sqlx::query_as(
        "select actor,origin,intent from go_command_policies where conversation_id=$1 order by created_at limit 1",
    )
    .bind(auto_conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(policy, ("owner".into(), "schedule".into(), "auto".into()));

    // Расписание с явным аккаунтом доходит до чата и привязки на реальном запуске.
    let explicit_id = {
        let (code, explicit) = send_json(
            &client,
            Method::POST,
            "/api/v1/schedules",
            "http-go-explicit-fire",
            Some(http_schedule_json(
                f.machine(),
                Some(json!({"kind": "explicit", "account": ACC_A})),
            )),
        )
        .await;
        assert_eq!(code, 200, "{explicit}");
        serde_json::from_value::<Uuid>(explicit["id"].clone())?
    };
    let explicit_run = due_and_tick(&f, explicit_id, base - TimeDelta::seconds(10)).await?;
    let explicit_detail = wait_state(&f.pool, explicit_run, "started").await;
    assert_eq!(explicit_detail["go"]["account"], ACC_A, "{explicit_detail}");
    let explicit_conversation: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(explicit_run)
            .fetch_one(&f.pool)
            .await?;
    let binding: (String, String) =
        sqlx::query_as("select account,harness from go_chat_bindings where conversation_id=$1")
            .bind(explicit_conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(binding, (ACC_A.into(), "opencode".into()));

    // Продолжение существующего именованного чата привязано к принятому разговору.
    let initial_input: Uuid = sqlx::query_scalar("select input_id from schedule_runs where id=$1")
        .bind(explicit_run)
        .fetch_one(&f.pool)
        .await?;
    sqlx::query("update inputs set state='accepted' where id=$1")
        .bind(initial_input)
        .execute(&f.pool)
        .await?;
    let mismatch = {
        let mut body = http_schedule_json(
            f.machine(),
            Some(json!({"kind": "explicit", "account": ACC_B})),
        );
        body["target"] =
            json!({"kind": "existing_session", "conversation_id": explicit_conversation});
        send_json(
            &client,
            Method::POST,
            "/api/v1/schedules",
            "http-go-existing-b",
            Some(body),
        )
        .await
    };
    assert_eq!(mismatch.0, 422, "{}", mismatch.1);
    let existing_id = {
        let mut body = http_schedule_json(
            f.machine(),
            Some(json!({"kind": "explicit", "account": ACC_A})),
        );
        body["target"] =
            json!({"kind": "existing_session", "conversation_id": explicit_conversation});
        let (code, body) = send_json(
            &client,
            Method::POST,
            "/api/v1/schedules",
            "http-go-existing-a",
            Some(body),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        serde_json::from_value::<Uuid>(body["id"].clone())?
    };
    // Продолжение без явного усилия сохраняет действующее усилие беседы (target_effort None).
    sqlx::query("update conversations set effort='high', pending_settings='{}'::jsonb where id=$1")
        .bind(explicit_conversation)
        .execute(&f.pool)
        .await?;
    let existing_run = due_and_tick(&f, existing_id, base + TimeDelta::seconds(5)).await?;
    wait_state(&f.pool, existing_run, "started").await;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(explicit_conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, 2);
    let (effort, pending): (String, Value) =
        sqlx::query_as("select effort, pending_settings from conversations where id=$1")
            .bind(explicit_conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(effort, "high");
    assert!(pending.get("effort").is_none(), "{pending}");
    let settings: Option<Value> = sqlx::query_scalar(
        "select c.payload->'settings' from commands c
           join inputs i on i.command_id=c.id
          where i.conversation_id=$1 and c.kind='go_input'
          order by i.input_seq desc limit 1",
    )
    .bind(explicit_conversation)
    .fetch_one(&f.pool)
    .await?;
    assert!(
        settings
            .as_ref()
            .and_then(|value| value.get("effort"))
            .is_none(),
        "{settings:?}"
    );
    let latest_policy: (String, String, String, Option<Uuid>) = sqlx::query_as(
        "select p.actor,p.origin,p.intent,p.approval_id
           from go_command_policies p join inputs i on i.command_id=p.command_id
          where i.conversation_id=$1 order by i.input_seq desc limit 1",
    )
    .bind(explicit_conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        latest_policy,
        ("owner".into(), "schedule".into(), "explicit".into(), None)
    );
    Ok(())
}

#[tokio::test]
async fn http_go_intent_rejects_malformed_and_inactive_without_fallback() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let (client, _dir) = f.http_client().await;
    let before: i64 = sqlx::query_scalar("select count(*) from schedules")
        .fetch_one(&f.pool)
        .await?;
    for (index, intent) in [
        json!("auto"),
        json!("go-a"),
        json!({"kind": "explicit"}),
        json!({"kind": "explicit", "account": null}),
        json!({"kind": "explicit", "account": ""}),
        json!({"kind": "explicit", "account": "Bad!"}),
        json!({"kind": "auto", "account": ACC_A}),
        json!({"kind": "other"}),
        json!({"kind": "explicit", "account": ACC_A, "extra": true}),
        json!({"kind": "auto", "extra": true}),
    ]
    .into_iter()
    .enumerate()
    {
        let (code, body) = send_json(
            &client,
            Method::POST,
            "/api/v1/schedules",
            &format!("http-bad-{index}"),
            Some(http_schedule_json(f.machine(), Some(intent.clone()))),
        )
        .await;
        assert!(
            (400..500).contains(&code),
            "malformed {intent}: {code} {body}"
        );
    }
    let after: i64 = sqlx::query_scalar("select count(*) from schedules")
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(after, before, "malformed schedules must not be stored");

    // Неподдерживаемый прямой исполнитель и несвязанный существующий чат отказывают сразу.
    let mut executor = http_schedule_json(
        f.machine(),
        Some(json!({"kind": "explicit", "account": ACC_A})),
    );
    executor["target"] = json!({
        "kind": "new_session",
        "machine_id": f.machine(),
        "workdir": "/tmp/w",
        "executor": {"harness": "opencode", "model": MODEL_PAID, "effort": "medium"},
        "permission_mode": "ask"
    });
    let (code, body) = send_json(
        &client,
        Method::POST,
        "/api/v1/schedules",
        "http-unsupported-executor",
        Some(executor),
    )
    .await;
    assert_eq!(code, 422, "{body}");
    let mut existing = http_schedule_json(
        f.machine(),
        Some(json!({"kind": "explicit", "account": ACC_A})),
    );
    existing["target"] =
        json!({"kind": "existing_session", "conversation_id": f.seed.conversation_id});
    let (code, body) = send_json(
        &client,
        Method::POST,
        "/api/v1/schedules",
        "http-unsupported-existing",
        Some(existing),
    )
    .await;
    assert_eq!(code, 422, "{body}");

    // Неактивный/необъявленный аккаунт не подменяется другим и не запускает сессию.
    let (code, created) = send_json(
        &client,
        Method::POST,
        "/api/v1/schedules",
        "http-inactive",
        Some(http_schedule_json(
            f.machine(),
            Some(json!({"kind": "explicit", "account": ACC_B})),
        )),
    )
    .await;
    assert_eq!(code, 200, "{created}");
    let id: Uuid = serde_json::from_value(created["id"].clone())?;
    let run = due_and_tick(&f, id, Utc::now() - TimeDelta::seconds(30)).await?;
    let (state, detail) = wait_settled(&f.pool, run).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(
        count(
            &f.pool,
            "select count(*) from conversations where owner_id=$1",
            f.owner()
        )
        .await?,
        1,
        "only the seed conversation may exist"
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
async fn mcp_go_intent_strict_wire_and_route_constraints() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    prepare_agent_schedule_target(&f).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let h = f.mcp_harness().await;
    for bad in [
        json!({"kind": "auto", "account": null}),
        json!({"kind": "auto", "account": ""}),
        json!({"kind": "explicit", "account": "Bad!"}),
        json!({"kind": "explicit", "account": "a".repeat(41)}),
    ] {
        let error = h
            .propose(agent_schedule_after(&f, Some(bad.clone())), None, 0)
            .await
            .expect_err(&format!("malformed {bad} must be refused"));
        assert_eq!(error.code.as_str(), "invalid_arguments", "{bad}: {error:?}");
    }
    let executor = json!({
        "kind": "new_session",
        "machine_id": f.machine(),
        "workdir": "/tmp/w",
        "executor": {"harness": "opencode", "model": MODEL_PAID, "effort": "medium"},
        "permission_mode": "ask"
    });
    let report = json!({
        "kind": "session_report",
        "conversation_id": f.seed.conversation_id
    });
    let existing = json!({
        "kind": "existing_session",
        "conversation_id": f.seed.conversation_id
    });
    for target in [executor, report, existing] {
        for intent in [
            json!({"kind": "explicit", "account": ACC_A}),
            json!({"kind": "auto"}),
        ] {
            let error = h
                .propose(
                    agent_schedule_with_target(&f, target.clone(), Some(intent.clone())),
                    None,
                    0,
                )
                .await
                .expect_err(&format!("unsupported target {target} / {intent}"));
            assert_eq!(
                error.code.as_str(),
                "invalid_arguments",
                "{target} / {intent}: {error:?}"
            );
        }
    }
    let requests: i64 = sqlx::query_scalar(
        "select count(*) from requests where conversation_id=$1 and kind='settings_change'",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(requests, 0, "refusals must not open cards");
    Ok(())
}

#[tokio::test]
async fn mcp_explicit_approval_fires_delegate_schedule_and_revocation_stops_after_cosmetic_edit()
-> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    prepare_agent_schedule_target(&f).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let caller_harness: String =
        sqlx::query_scalar("select harness from conversations where id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await?;
    let caller_mode: String =
        sqlx::query_scalar("select permission_mode from conversations where id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await?;
    let h = f.mcp_harness().await;
    let (request, payload) = h
        .open_card(
            agent_schedule_after(&f, Some(json!({"kind": "explicit", "account": ACC_A}))),
            None,
            0,
        )
        .await;
    assert_eq!(payload["before"], Value::Null);
    assert_eq!(
        payload["after"]["go_intent"],
        json!({"kind": "explicit", "account": ACC_A})
    );
    assert_eq!(payload["after"]["go_account"], ACC_A);
    h.allow_card(request).await;
    assert_eq!(h.request_state(request).await, "decision_applied");
    let (id, intent, account): (Uuid, Option<String>, Option<String>) =
        sqlx::query_as("select id,go_intent,go_account from schedules where owner_id=$1")
            .bind(f.owner())
            .fetch_one(&f.pool)
            .await?;
    let (author, harness, mode, machine): (bool, Option<String>, Option<String>, Option<Uuid>) =
        sqlx::query_as(
            "select agent_origin,agent_origin_harness,agent_origin_mode,agent_origin_machine_id
           from schedules where owner_id=$1",
        )
        .bind(f.owner())
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(intent.as_deref(), Some("explicit"));
    assert_eq!(account.as_deref(), Some(ACC_A));
    assert!(author);
    assert_eq!(harness.as_deref(), Some(caller_harness.as_str()));
    assert_eq!(mode.as_deref(), Some(caller_mode.as_str()));
    assert_eq!(machine, Some(f.machine()));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from go_explicit_approvals where owner_id=$1"
        )
        .bind(f.owner())
        .fetch_one(&f.pool)
        .await?,
        0,
        "recurring schedule must not consume or create a one-shot approval"
    );

    let base = Utc::now();
    let first = due_and_tick(&f, id, base - TimeDelta::seconds(30)).await?;
    let detail = wait_state(&f.pool, first, "started").await;
    assert_eq!(detail["go"]["account"], ACC_A, "{detail}");
    let conversation_id: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(first)
            .fetch_one(&f.pool)
            .await?;
    let binding: (String, String) =
        sqlx::query_as("select account,harness from go_chat_bindings where conversation_id=$1")
            .bind(conversation_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(binding, (ACC_A.into(), "opencode".into()));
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
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from go_explicit_approvals where owner_id=$1"
        )
        .bind(f.owner())
        .fetch_one(&f.pool)
        .await?,
        0
    );

    let before = owned_counts(&f).await?;
    let response = h
        .client
        .send(
            Method::PATCH,
            &format!("/api/v1/schedules/{id}"),
            Some("owner-cosmetic-mcp"),
            Some(json!({"base_revision": 1, "name": "Имя владельца"})),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let patched: Value = response.json();
    assert_eq!(
        patched["go_intent"],
        json!({"kind": "explicit", "account": ACC_A})
    );
    assert_eq!(patched["revision"], 2);
    let after_patch: (
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "select go_intent,go_account,agent_origin,agent_origin_harness,agent_origin_mode
               from schedules where id=$1",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(after_patch.0.as_deref(), Some("explicit"));
    assert_eq!(after_patch.1.as_deref(), Some(ACC_A));
    assert!(
        after_patch.2,
        "cosmetic owner edit preserves authored origin"
    );
    assert_eq!(after_patch.3.as_deref(), Some(caller_harness.as_str()));
    assert_eq!(after_patch.4.as_deref(), Some(caller_mode.as_str()));

    f.save_permissions(ACC_A, false, false).await?;
    let denied = due_and_tick(&f, id, base + TimeDelta::seconds(30)).await?;
    let (state, denied_detail) = wait_settled(&f.pool, denied).await;
    assert_ne!(state, "started", "{denied_detail}");
    assert_eq!(
        owned_counts(&f).await?,
        before,
        "revoked delegate must not add assignment, input or command"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from go_explicit_approvals where owner_id=$1"
        )
        .bind(f.owner())
        .fetch_one(&f.pool)
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn mcp_auto_approval_and_legacy_proposal_fire_on_real_rows() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    prepare_agent_schedule_target(&f).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let mut h = f.mcp_harness().await;
    let auto_after = agent_schedule_after(&f, Some(json!({"kind": "auto"})));
    let (auto_request, auto_payload) = h.open_card(auto_after.clone(), None, 0).await;
    assert_eq!(auto_payload["after"]["go_intent"], json!({"kind": "auto"}));
    assert_eq!(auto_payload["after"]["go_account"], Value::Null);
    let replay = h.propose(auto_after, None, 0).await.unwrap();
    assert_eq!(replay["status"], "pending_approval");
    assert_eq!(replay["request_id"], json!(auto_request));
    let conflict = h
        .propose(agent_schedule_after(&f, None), None, 0)
        .await
        .unwrap_err();
    assert_eq!(conflict.code.as_str(), "invalid_arguments");
    assert!(
        conflict.message.contains("operation_key_conflict"),
        "{}",
        conflict.message
    );
    let requests: Vec<(Uuid, String)> = sqlx::query_as(
        "select id,state from requests
          where conversation_id=$1 and kind='settings_change'",
    )
    .bind(h.caller.conversation_id)
    .fetch_all(&f.pool)
    .await?;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0], (auto_request, "open".to_owned()));
    h.allow_card(auto_request).await;
    assert_eq!(h.request_state(auto_request).await, "decision_applied");
    let auto_id: Uuid = sqlx::query_scalar(
        "select id from schedules where owner_id=$1 and go_intent='auto' and go_account is null",
    )
    .bind(f.owner())
    .fetch_one(&f.pool)
    .await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "select agent_origin from schedules where id=$1 and owner_id=$2",
        )
        .bind(auto_id)
        .bind(f.owner())
        .fetch_one(&f.pool)
        .await?
    );
    let base = Utc::now();
    let auto_run = due_and_tick(&f, auto_id, base - TimeDelta::seconds(30)).await?;
    let auto_detail = wait_state(&f.pool, auto_run, "started").await;
    assert_eq!(auto_detail["go"]["account"], ACC_A, "{auto_detail}");
    let auto_conversation: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(auto_run)
            .fetch_one(&f.pool)
            .await?;
    let policy: (String, String, String, Option<Uuid>) = sqlx::query_as(
        "select actor,origin,intent,approval_id from go_command_policies
          where conversation_id=$1 order by created_at limit 1",
    )
    .bind(auto_conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        policy,
        ("delegate".into(), "schedule".into(), "auto".into(), None)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from go_explicit_approvals where owner_id=$1"
        )
        .bind(f.owner())
        .fetch_one(&f.pool)
        .await?,
        0
    );

    // Старое предложение без go_intent создаёт прежнее расписание и идёт прежним путём.
    // Отдельная карточка без operation_key получает новый call_id, как у нового вызова MCP.
    h.caller.call_id = Uuid::now_v7();
    let (legacy_request, legacy_payload) =
        h.open_card(agent_schedule_after(&f, None), None, 0).await;
    assert_ne!(legacy_request, auto_request);
    assert_eq!(legacy_payload["after"]["go_intent"], Value::Null);
    assert_eq!(legacy_payload["after"]["go_account"], Value::Null);
    h.allow_card(legacy_request).await;
    assert_eq!(h.request_state(legacy_request).await, "decision_applied");
    let legacy_id: Uuid = sqlx::query_scalar(
        "select id from schedules
          where owner_id=$1 and go_intent is null and go_account is null and id<>$2
          order by created_at desc limit 1",
    )
    .bind(f.owner())
    .bind(auto_id)
    .fetch_one(&f.pool)
    .await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "select agent_origin from schedules where id=$1 and owner_id=$2",
        )
        .bind(legacy_id)
        .bind(f.owner())
        .fetch_one(&f.pool)
        .await?
    );
    let legacy_run = due_and_tick(&f, legacy_id, base + TimeDelta::seconds(30)).await?;
    let (legacy_state, legacy_detail) = wait_settled(&f.pool, legacy_run).await;
    assert_eq!(legacy_state, "started", "{legacy_detail}");
    assert!(
        legacy_detail.get("go").is_none(),
        "legacy schedule must not opt into named Go: {legacy_detail}"
    );
    let legacy_conversation: Uuid =
        sqlx::query_scalar("select session_id from schedule_runs where id=$1")
            .bind(legacy_run)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from go_chat_bindings where conversation_id=$1",
        )
        .bind(legacy_conversation)
        .fetch_one(&f.pool)
        .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from go_command_policies where conversation_id=$1",
        )
        .bind(legacy_conversation)
        .fetch_one(&f.pool)
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn mcp_explicit_revocation_between_open_and_approval_refuses_changes() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    prepare_agent_schedule_target(&f).await?;
    f.save_permissions(ACC_A, false, true).await?;
    let h = f.mcp_harness().await;
    let (request, payload) = h
        .open_card(
            agent_schedule_after(&f, Some(json!({"kind": "explicit", "account": ACC_A}))),
            None,
            0,
        )
        .await;
    assert_eq!(
        payload["after"]["go_intent"],
        json!({"kind": "explicit", "account": ACC_A})
    );
    f.save_permissions(ACC_A, false, false).await?;
    h.allow_card(request).await;
    assert_eq!(h.request_state(request).await, "decision_not_applied");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from schedules where owner_id=$1")
            .bind(f.owner())
            .fetch_one(&f.pool)
            .await?,
        0,
        "revoked delegate consent must not persist a schedule"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from conversations where owner_id=$1")
            .bind(f.owner())
            .fetch_one(&f.pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from go_chat_bindings where owner_id=$1",)
            .bind(f.owner())
            .fetch_one(&f.pool)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where owner_id=$1 and conversation_id<>$2",
        )
        .bind(f.owner())
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from commands c join conversations v on v.id=c.conversation_id
              where v.owner_id=$1 and v.id<>$2",
        )
        .bind(f.owner())
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from quota_turn_assignments
              where owner_id=$1 and conversation_id<>$2",
        )
        .bind(f.owner())
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn closed_release_refuses_named_authorization_and_fire_but_keeps_legacy_edits() -> TestResult
{
    let f = fixture_closed(&[ACC_A], &[(ACC_A, 20)]).await?;
    prepare_agent_schedule_target(&f).await?;
    {
        let mut conn = f.pool.acquire().await?;
        let outcome = go_declarations::apply_report_declarations_in_tx(
            &mut conn,
            f.owner(),
            f.machine(),
            f.connection,
            f.restore,
            false,
            None,
            Utc::now(),
        )
        .await?;
        assert_eq!(outcome, DeclarationOutcome::Unsupported);
    }
    f.save_permissions(ACC_A, true, true).await?;
    let h = f.mcp_harness().await;
    for intent in [
        json!({"kind": "explicit", "account": ACC_A}),
        json!({"kind": "auto"}),
    ] {
        let error = h
            .propose(agent_schedule_after(&f, Some(intent.clone())), None, 0)
            .await
            .expect_err(&format!("closed release must refuse {intent}"));
        assert_eq!(
            error.code.as_str(),
            "invalid_arguments",
            "{intent}: {error:?}"
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from requests where conversation_id=$1 and kind='settings_change'",
        )
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await?,
        0,
        "closed release must not open named schedule cards"
    );

    let (client, _dir) = f.http_client().await;
    let (code, created) = send_json(
        &client,
        Method::POST,
        "/api/v1/schedules",
        "closed-explicit",
        Some(http_schedule_json(
            f.machine(),
            Some(json!({"kind": "explicit", "account": ACC_A})),
        )),
    )
    .await;
    assert_eq!(code, 200, "{created}");
    let id: Uuid = serde_json::from_value(created["id"].clone())?;
    let (code, edited) = send_json(
        &client,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "closed-explicit-edit",
        Some(json!({"base_revision": 1, "name": "Правка владельца"})),
    )
    .await;
    assert_eq!(code, 200, "{edited}");
    assert_eq!(
        edited["go_intent"],
        json!({"kind": "explicit", "account": ACC_A})
    );
    let before_fire = owned_counts(&f).await?;
    let named_run = due_and_tick(&f, id, Utc::now() - TimeDelta::seconds(30)).await?;
    let (state, detail) = wait_settled(&f.pool, named_run).await;
    assert_ne!(state, "started", "{detail}");
    assert_eq!(
        owned_counts(&f).await?,
        before_fire,
        "closed named fire must not create assignment, input or command"
    );

    // Прежний путь без намерения продолжает работать при закрытом выпуске.
    let mut legacy = http_schedule_json(f.machine(), None);
    legacy["target"] = json!({
        "kind": "existing_session",
        "conversation_id": f.seed.conversation_id
    });
    let (code, legacy) = send_json(
        &client,
        Method::POST,
        "/api/v1/schedules",
        "closed-legacy",
        Some(legacy),
    )
    .await;
    assert_eq!(code, 200, "{legacy}");
    assert_eq!(legacy["go_intent"], Value::Null);
    let legacy_id: Uuid = serde_json::from_value(legacy["id"].clone())?;
    let legacy_run = due_and_tick(&f, legacy_id, Utc::now() - TimeDelta::seconds(20)).await?;
    let legacy_detail = wait_state(&f.pool, legacy_run, "started").await;
    assert!(legacy_detail.get("go").is_none(), "{legacy_detail}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from inputs where conversation_id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from go_chat_bindings where owner_id=$1",)
            .bind(f.owner())
            .fetch_one(&f.pool)
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn public_create_update_wrappers_keep_embedded_go_intent_and_reject_conflict() -> TestResult {
    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let mut req = new_schedule(new_chat_target(f.machine()));
    req.go_intent = Some(ScheduleGoIntentValue::Explicit {
        account: ACC_A.into(),
    });
    let created = super::create(
        &f.pool,
        f.owner(),
        "wrapper-embedded-create",
        req.clone(),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        created.go_intent,
        Some(ScheduleGoIntentValue::Explicit {
            account: ACC_A.into()
        })
    );
    assert_eq!(created.go_account.as_deref(), Some(ACC_A));
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(created.id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(stored, (Some("explicit".into()), Some(ACC_A.into())));
    let replay = super::create(
        &f.pool,
        f.owner(),
        "wrapper-embedded-create",
        req.clone(),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(replay.id, created.id);
    assert_eq!(replay.revision, 1);
    let mut changed_req = req.clone();
    changed_req.go_intent = Some(ScheduleGoIntentValue::Auto);
    assert!(matches!(
        super::create(
            &f.pool,
            f.owner(),
            "wrapper-embedded-create",
            changed_req,
            Utc::now(),
            Uuid::now_v7(),
        )
        .await,
        Err(ScheduleError::Conflict(_))
    ));
    assert!(matches!(
        create_with_go_intent(
            &f.pool,
            f.owner(),
            "wrapper-embedded-conflict",
            req.clone(),
            ScheduleGoIntent::Auto,
            Utc::now(),
            Uuid::now_v7(),
        )
        .await,
        Err(ScheduleError::Invalid("conflicting_go_intent"))
    ));

    let legacy_req = new_schedule(new_chat_target(f.machine()));
    assert!(legacy_req.go_intent.is_none());
    let legacy = super::create(
        &f.pool,
        f.owner(),
        "wrapper-legacy",
        legacy_req,
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(legacy.go_intent, None);
    let patch = PatchSchedule {
        base_revision: legacy.revision,
        name: Some("Встраиваемый выбор".into()),
        cron: None,
        timezone: None,
        target: None,
        prompt: None,
        precheck: None,
        precheck_timeout_seconds: None,
        catch_up_minutes: None,
        overlap: None,
        title_template: None,
        native_auto_revision: None,
        go_intent: Some(Some(ScheduleGoIntentValue::Explicit {
            account: ACC_A.into(),
        })),
    };
    let updated = super::update(
        &f.pool,
        f.owner(),
        legacy.id,
        "wrapper-embedded-update",
        patch.clone(),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        updated.go_intent,
        Some(ScheduleGoIntentValue::Explicit {
            account: ACC_A.into()
        })
    );
    assert_eq!(updated.go_account.as_deref(), Some(ACC_A));
    let update_replay = super::update(
        &f.pool,
        f.owner(),
        legacy.id,
        "wrapper-embedded-update",
        patch.clone(),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(update_replay.id, updated.id);
    assert_eq!(update_replay.revision, updated.revision);
    assert!(matches!(
        update_with_go_intent(
            &f.pool,
            f.owner(),
            ScheduleUpdateRequest {
                key: "wrapper-update-conflict",
                id: legacy.id,
                patch,
                go_intent: Some(ScheduleGoIntent::Auto),
                now: Utc::now(),
                correlation_id: Uuid::now_v7(),
            },
        )
        .await,
        Err(ScheduleError::Invalid("conflicting_go_intent"))
    ));
    let omitted = PatchSchedule {
        base_revision: updated.revision,
        name: Some("Имя без смены".into()),
        cron: None,
        timezone: None,
        target: None,
        prompt: None,
        precheck: None,
        precheck_timeout_seconds: None,
        catch_up_minutes: None,
        overlap: None,
        title_template: None,
        native_auto_revision: None,
        go_intent: None,
    };
    let preserved = super::update(
        &f.pool,
        f.owner(),
        legacy.id,
        "wrapper-update-preserve",
        omitted,
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        preserved.go_intent,
        Some(ScheduleGoIntentValue::Explicit {
            account: ACC_A.into()
        })
    );
    let clear = PatchSchedule {
        base_revision: preserved.revision,
        name: None,
        cron: None,
        timezone: None,
        target: None,
        prompt: None,
        precheck: None,
        precheck_timeout_seconds: None,
        catch_up_minutes: None,
        overlap: None,
        title_template: None,
        native_auto_revision: None,
        go_intent: Some(None),
    };
    let cleared = super::update(
        &f.pool,
        f.owner(),
        legacy.id,
        "wrapper-update-clear",
        clear,
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(cleared.go_intent, None);
    assert_eq!(cleared.go_account, None);
    Ok(())
}

async fn sweep_progress(expire: bool, side: bool) -> TestResult {
    use crate::scheduler::{NewScheduled, schedule_message, sweep_faults};

    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    sqlx::query(
        "insert into push_settings(waiting,turn_finished,failures) values(false,false,true)",
    )
    .execute(&f.pool)
    .await?;
    let id = create(
        &f,
        ScheduleTarget::ExistingSession {
            conversation_id: f.seed.conversation_id,
        },
        ScheduleGoIntent::Absent,
        false,
    )
    .await?;
    let now = at(0);
    let other = testkit::seed_conversation(&f.pool, f.owner(), f.machine()).await;
    let message = schedule_message(
        &f.pool,
        f.owner(),
        "sweep-progress",
        NewScheduled {
            conversation_id: other,
            run_at: now + TimeDelta::seconds(2),
            content: vec![crate::delivery::ContentBlock::Text {
                text: "delayed".into(),
            }],
            attachment_ids: vec![],
        },
        now,
        Uuid::now_v7(),
    )
    .await?;
    sweep_faults::set(expire, side);
    let run_id = due_and_tick(&f, id, now + TimeDelta::seconds(3)).await?;
    wait_state(&f.pool, run_id, "started").await;
    let alerts = || {
        sqlx::query_scalar::<_, String>(
            "select payload->>'service' from owner_pushes where payload->>'code'='service_failure'
             order by 1",
        )
        .fetch_all(&f.pool)
    };
    assert!(alerts().await?.is_empty());
    for seconds in [5, 6] {
        f.scheduler.tick(now + TimeDelta::seconds(seconds)).await?;
    }
    let counts: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from schedule_runs where schedule_id=$1),
                (select count(*) from inputs where conversation_id=$2),
                (select count(*) from inputs where idempotency_key=$3)",
    )
    .bind(id)
    .bind(f.seed.conversation_id)
    .bind(format!("sched:{}", message.id))
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(counts, (1, 1, 1));
    let mut expected = Vec::new();
    if expire {
        expected.push("expire_pending");
    }
    if side {
        expected.push("side_sweep");
    }
    assert_eq!(alerts().await?, expected);
    sweep_faults::set(false, false);
    f.scheduler.tick(now + TimeDelta::seconds(7)).await?;
    Ok(())
}

#[tokio::test]
async fn sweep_progress_control() -> TestResult {
    sweep_progress(false, false).await
}

#[tokio::test]
async fn sweep_progress_expire() -> TestResult {
    sweep_progress(true, false).await
}

#[tokio::test]
async fn sweep_progress_side() -> TestResult {
    sweep_progress(false, true).await
}

#[tokio::test]
async fn sweep_progress_both() -> TestResult {
    sweep_progress(true, true).await
}

#[cfg(feature = "testkit")]
async fn supervised_admission(crash: bool, lose_lock: bool) -> TestResult {
    use crate::background::tests::{arm, reached};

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
    sqlx::query("update schedules set next_fire_at=$2 where id=$1")
        .bind(id)
        .bind(at(0))
        .execute(&f.pool)
        .await?;
    let _gate = (!crash).then(|| fault::arm_guarded_stall(id));
    let mut entry = arm("scheduler", 0);
    let mut admission = arm("admission", usize::from(crash));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(f.scheduler.clone().run(stopped));
    reached(&mut admission, 1).await;
    let run_id: Uuid = sqlx::query_scalar("select id from schedule_runs where schedule_id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await?;
    if crash {
        assert!(crate::singleton::down_services(&f.pool).contains(&"scheduler"));
        assert!(!is_admitting(&run_id));
        // Только истёкшая аренда допускает нового владельца заявки.
        sqlx::query("update schedule_runs set lease_at=now()-interval '1 hour' where id=$1")
            .bind(run_id)
            .execute(&f.pool)
            .await?;
        f.scheduler.notify();
        reached(&mut admission, 2).await;
        wait_state(&f.pool, run_id, "started").await;
        assert_eq!(*entry.borrow(), 1, "child panic restarted the scheduler");
    } else {
        assert!(is_admitting(&run_id));
        if lose_lock {
            let terminated: bool = sqlx::query_scalar(
                "select pg_terminate_backend(pid) from pg_locks where locktype='advisory' and granted
                 and database=(select oid from pg_database where datname=current_database())
                 and classid::bigint=((hashtextextended('canterlot:scheduler',0)>>32)&4294967295)
                 and objid::bigint=(hashtextextended('canterlot:scheduler',0)&4294967295)
                 and objsubid=1",
            )
            .fetch_one(&f.pool)
            .await?;
            assert!(terminated);
            reached(&mut entry, 2).await;
            assert!(
                !is_admitting(&run_id),
                "orphan admission after leader change"
            );
        }
    }
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task).await??;
    assert!(!is_admitting(&run_id), "orphan admission after stop");
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, i64::from(crash));
    Ok(())
}

#[cfg(feature = "testkit")]
#[tokio::test]
async fn supervised_admission_recovers_lease_after_child_panic() -> TestResult {
    supervised_admission(true, false).await
}

#[cfg(feature = "testkit")]
#[tokio::test]
async fn supervised_admission_drops_guard_before_stop_returns() -> TestResult {
    supervised_admission(false, false).await
}

#[tokio::test]
async fn sibling_admission_panic_preserves_precheck_reply() -> TestResult {
    use crate::background::tests::{arm, reached};
    use canterlot_proto::worker::v1::{
        PrecheckFinished, PrecheckResult, control_down, precheck_result,
    };

    let f = fixture(&[ACC_A], &[(ACC_A, 20)]).await?;
    let target = || ScheduleTarget::ExistingSession {
        conversation_id: f.seed.conversation_id,
    };
    let a = create(&f, target(), ScheduleGoIntent::Absent, false).await?;
    let b = create(&f, target(), ScheduleGoIntent::Absent, false).await?;
    sqlx::query("update schedules set next_fire_at=$2, precheck='synthetic' where id=$1")
        .bind(a)
        .bind(at(0))
        .execute(&f.pool)
        .await?;
    let registry = Registry::new(Default::default());
    let mut session = testkit::fake_session(
        &registry,
        f.machine(),
        &["pilot_v1", "instructions_v1", "schedule_precheck_v1"],
        true,
    );
    let scheduler = f
        .scheduler
        .clone()
        .with_limits(registry.clone(), Default::default());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(scheduler.clone().run(stopped));
    let request = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(frame) = session.commands.recv().await {
            if let Some(control_down::Msg::SchedulePrecheck(request)) = frame.msg {
                return request;
            }
        }
        panic!("no precheck");
    })
    .await?;
    let run: Uuid = sqlx::query_scalar(
        "select id from schedule_runs where schedule_id=$1 and state='prechecking'",
    )
    .bind(a)
    .fetch_one(&f.pool)
    .await?;
    assert!(is_admitting(&run));
    let mut fail = arm("admission", 1);
    sqlx::query("update schedules set next_fire_at=$2 where id=$1")
        .bind(b)
        .bind(at(0))
        .execute(&f.pool)
        .await?;
    scheduler.notify();
    reached(&mut fail, 1).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !crate::singleton::down_services(&f.pool).contains(&"scheduler") {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        is_admitting(&run),
        "sibling panic abandoned an outstanding precheck"
    );
    registry.finish_precheck(
        f.machine(),
        registry.connection_id(f.machine()).unwrap(),
        PrecheckResult {
            attempt_id: request.attempt_id,
            outcome: Some(precheck_result::Outcome::Finished(PrecheckFinished {
                exit_code: 0,
                timed_out: false,
                output_tail: String::new(),
            })),
        },
    );
    wait_state(&f.pool, run, "started").await;
    stop.send(true).unwrap();
    task.await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from inputs where conversation_id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await?,
        1
    );
    Ok(())
}

#[cfg(feature = "testkit")]
#[tokio::test]
async fn supervised_admission_drops_guard_on_leadership_loss() -> TestResult {
    supervised_admission(false, true).await
}
