//! Очередь запусков C2: постановка, задание `spawn_dequeue`, отмена, страж, сроки.

use std::{collections::BTreeMap, sync::Arc};

use axum::http::Method;
use canterlot_hub::{
    activity::Thresholds,
    config::{ActivityConfig, LimitsConfig, SchedulerConfig, SessionToolsConfig},
    crunch::JobOutcome,
    dispatcher::Dispatcher,
    go_declarations,
    go_intent::GoIntentInput,
    go_policy::{self, PolicyNamedAuthority},
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
        RecordedPollReply,
    },
    http,
    pricing::PriceBook,
    requests::{self, DecisionResult},
    scheduler::{ClaimedJob, JobKind, Scheduler},
    schedules::{self, NewSchedule, OverlapPolicy, RouteTarget, ScheduleTarget},
    session::Registry,
    session_tools::{
        self, Caller, TOOLS, ToolContext, ToolErrorCode as Code, jobs, routing,
        routing::{Candidate, Policy, ProviderThresholds, TaskType, UnknownLimits},
        settle::SettleConfig,
        spawn_queue,
    },
    testkit::{self, FakeSession, TestClient},
};
use canterlot_proto::{
    go_declarations::SCHEMA_VERSION,
    requests::{DecisionPayload, PermissionBehavior},
    worker::v1::{
        GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel, GoSourceDeclaration,
        GoSourceState, GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow,
        GoUsageWindowStatus,
    },
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::locks::{assert_free, pid, waiting_behind};
#[path = "spawn_queue/paid_auto_start_now.rs"]
mod paid_auto_start_now;

const CAPABILITIES: [&str; 3] = ["pilot_v1", "instructions_v1", "session_tools_v1"];

struct Fx {
    pool: PgPool,
    context: ToolContext,
    owner: Uuid,
    machine: Uuid,
    parent: Uuid,
    execution: Uuid,
    session: Option<FakeSession>,
}

fn model(id: &str, efforts: &[&str]) -> Value {
    json!({"id": id, "title": id, "efforts": efforts})
}

async fn catalog(pool: &PgPool, machine: Uuid, harness: &str, provider: &str, models: Value) {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,images,settings_midsession,
                                       permission_modes,models,settings_midsession_effort)
         values($1,$2,$3,$2,true,true,'[\"owner\",\"ask\",\"bypass\",\"read_only\"]',$4,true)",
    )
    .bind(machine)
    .bind(harness)
    .bind(provider)
    .bind(models)
    .execute(pool)
    .await
    .unwrap();
}

async fn catalog_account(
    pool: &PgPool,
    machine: Uuid,
    harness: &str,
    provider: &str,
    account: &str,
    models: Value,
) {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,images,
                                       settings_midsession,permission_modes,models,
                                       settings_midsession_effort)
         values($1,$2,$3,$2,$4,true,true,'[\"owner\",\"ask\",\"bypass\",\"read_only\"]',$5,true)
         on conflict(machine_id,harness) do update set
           provider=excluded.provider,account=excluded.account,models=excluded.models,
           permission_modes=excluded.permission_modes",
    )
    .bind(machine)
    .bind(harness)
    .bind(provider)
    .bind(account)
    .bind(models)
    .execute(pool)
    .await
    .unwrap();
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        // Фикстуры создают детей вплотную: пауза запусков включается только там,
        // где её проверяют, чтобы не менять смысл старых сценариев очереди.
        Self::with_config(pool, no_stagger()).await
    }

    async fn with_config(pool: PgPool, config: SessionToolsConfig) -> Self {
        let seed = testkit::seed(&pool).await;
        let registry = Registry::new(Default::default());
        let session = testkit::fake_session(&registry, seed.machine_id, &CAPABILITIES, true);
        for (harness, provider, models) in [
            (
                "opencode",
                "opencode",
                json!([
                    model(
                        "opencode-go/deepseek-v4.1-flash",
                        &["low", "medium", "high"]
                    ),
                    model("opencode-go/beam-free", &["low", "medium"]),
                ]),
            ),
            (
                "claude_code",
                "claude",
                json!([model("opus[1m]", &["low", "medium", "high"])]),
            ),
        ] {
            catalog(&pool, seed.machine_id, harness, provider, models).await;
        }
        sqlx::query(
            "update machines set availability='available',capabilities=array['pilot_v1'],limits_ok=true,
               allowed_roots='[\"/tmp\"]',worktree_root='/data/worktrees' where id=$1",
        )
        .bind(seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update conversations set title='Родитель',harness='opencode',model='opencode-go/beam-free',
               effort='medium',permission_mode='bypass',workdir='/tmp/w',memory_domain='personal' where id=$1",
        )
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
        let started = canterlot_hub::executions::start(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(seed.owner_id)
            .bind(json!([
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash"},
                {"harness":"opencode","model":"opencode-go/beam-free"},
                {"harness":"claude_code","model":"opus[1m]"},
            ]))
            .execute(&pool)
            .await
            .unwrap();
        let (_dispatcher, _) = Dispatcher::channel();
        Self {
            context: ToolContext {
                memory: Default::default(),
                pool: pool.clone(),
                config: Arc::new(config),
                limits: Default::default(),
                settle: SettleConfig {
                    idle_quiet: std::time::Duration::from_secs(5),
                    idle_background_max: std::time::Duration::from_secs(15 * 60),
                    nudge_enabled: true,
                },
                alarms_enabled: true,
                nudge_enabled: true,
                routing_enabled: true,
                routing_stale: std::time::Duration::from_secs(1800),
                routing_queue_horizon: std::time::Duration::from_secs(6 * 3600),
                spawn_queue: Default::default(),
                guards: Default::default(),
                dispatcher: None,
                cloud: None,
                registry,
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
            pool,
            owner: seed.owner_id,
            machine: seed.machine_id,
            parent: seed.conversation_id,
            execution: started.execution_id,
            session: Some(session),
        }
    }

    fn caller(&self) -> Caller {
        self.caller_with(Uuid::now_v7())
    }

    fn caller_with(&self, call_id: Uuid) -> Caller {
        Caller {
            owner_id: self.owner,
            conversation_id: self.parent,
            execution_id: self.execution,
            machine_id: self.machine,
            call_id,
        }
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, session_tools::ToolError> {
        session_tools::call(&self.context, &self.caller(), tool, args).await
    }

    async fn spawn_direct(&self) -> Result<Value, session_tools::ToolError> {
        self.call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
        )
        .await
    }

    /// Запуск вне белого списка ждёт решения владельца карточкой `spawn_approval`.
    async fn spawn_pending(&self) -> Uuid {
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(self.owner)
            .bind(json!([{"harness":"opencode","model":"opencode-go/beam-free"}]))
            .execute(&self.pool)
            .await
            .unwrap();
        let answer = self
            .call(
                "sessions.spawn",
                json!({
                    "harness":"opencode",
                    "model":"opencode-go/deepseek-v4.1-flash",
                    "brief":"b"
                }),
            )
            .await
            .unwrap();
        assert_eq!(answer["status"], "pending_approval", "{answer}");
        serde_json::from_value(answer["request_id"].clone()).unwrap()
    }

    async fn children(&self) -> i64 {
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(self.parent)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn run_job(&self, payload: Value) -> JobOutcome {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(self.parent),
            run_at: Utc::now(),
            payload,
            attempts: 0,
        };
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
            limits: Some((*self.context.limits).clone()),
        };
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            Utc::now(),
            Uuid::now_v7(),
            Some(&self.context.registry),
            &self.context.settle,
            &thresholds,
            Some(&runtime),
            None,
            &LimitsConfig::default(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    }

    async fn runtime_call(
        &self,
        queue_id: Uuid,
        start_now: bool,
    ) -> Result<spawn_queue::StartNowOutcome, session_tools::ToolError> {
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
            limits: Some((*self.context.limits).clone()),
        };
        let mut tx = self.pool.begin().await.unwrap();
        let result = if start_now {
            spawn_queue::start_now_in_tx(
                &mut tx,
                &runtime,
                self.owner,
                self.parent,
                queue_id,
                Uuid::now_v7(),
                Utc::now(),
            )
            .await
        } else {
            unreachable!()
        };
        tx.commit().await.unwrap();
        result
    }

    async fn run_dequeue(&self, queue_id: Uuid, now: DateTime<Utc>) -> JobOutcome {
        self.run_dequeue_for(self.parent, queue_id, now).await
    }

    async fn run_dequeue_for(
        &self,
        parent: Uuid,
        queue_id: Uuid,
        now: DateTime<Utc>,
    ) -> JobOutcome {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(parent),
            run_at: now,
            payload: json!({"action":"spawn_dequeue","queue_id":queue_id}),
            attempts: 0,
        };
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
            limits: Some((*self.context.limits).clone()),
        };
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            now,
            Uuid::now_v7(),
            Some(&self.context.registry),
            &self.context.settle,
            &thresholds,
            Some(&runtime),
            None,
            &canterlot_hub::config::LimitsConfig::default(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    }
}

async fn child_of(pool: &PgPool, parent: Uuid, harness: &str, model: &str, state: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir,model,effort,parent_conversation_id,spawn_depth,memory_domain)
         values($1,(select owner_id from conversations where id=$2),$3,$4,'/tmp/w',$5,'high',$2,1,
                (select memory_domain from conversations where id=$2))",
    )
    .bind(id)
    .bind(parent)
    .bind(sqlx::query_scalar::<_, Uuid>("select machine_id from conversations where id=$1").bind(parent).fetch_one(pool).await.unwrap())
    .bind(harness)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into queue_state(conversation_id) values($1) on conflict do nothing")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into conversation_derived(conversation_id,activity_state,queue_queued) values($1,$2,0)",
    )
    .bind(id)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Десять запусков в окне частоты: одиннадцатый встаёт в очередь.
async fn fill_rate(pool: &PgPool, parent: Uuid) {
    for _ in 0..10 {
        child_of(pool, parent, "opencode", "opencode-go/beam-free", "idle").await;
    }
}

async fn queue_row(
    pool: &PgPool,
    id: Uuid,
) -> (String, String, Value, Option<Uuid>, DateTime<Utc>) {
    sqlx::query_as("select state,reason,detail,child_id,not_before from spawn_queue where id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Сохранённые аргументы элемента очереди: очередь видит канонический маршрут.
async fn queue_args(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("select spec->'args' from spawn_queue where id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn make_due(pool: &PgPool, id: Uuid) {
    sqlx::query("update spawn_queue set not_before=now()-interval '1 second' where id=$1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn notes_for(pool: &PgPool, parent: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "select payload->>'text' from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note' and payload->>'text' like '%Queued spawn%'",
    )
    .bind(parent)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn low_disk(pool: &PgPool, machine: Uuid) {
    sqlx::query(
        "insert into machine_metrics(machine_id,machine_time_ms,cpu_cores,cpu_permille,
              mem_total_bytes,mem_available_bytes,load1_centi,load5_centi,load15_centi,disks,executions,observed_at)
         values($1,0,8,100,16000000000,12000000000,40,40,40,
           '[{\"mount\":\"/\",\"total_bytes\":100000000000,\"free_bytes\":12000000000}]'::jsonb,'[]',now())
         on conflict (machine_id) do update set machine_time_ms=0,cpu_cores=8,cpu_permille=100,
           mem_total_bytes=16000000000,mem_available_bytes=12000000000,load1_centi=40,load5_centi=40,load15_centi=40,
           disks='[{\"mount\":\"/\",\"total_bytes\":100000000000,\"free_bytes\":12000000000}]'::jsonb,
           executions='[]'::jsonb,observed_at=now()",
    )
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
}

const GO_MODEL: &str = "opencode-go/deepseek-v4.1-flash";
const GO_ACC_A: &str = "go-a";
const GO_ACC_B: &str = "go-b";

fn go_profile(account: &str) -> Uuid {
    match account {
        GO_ACC_A => Uuid::from_u128(0x4590_0000_0000_7000_8000_0000_0000_0001),
        GO_ACC_B => Uuid::from_u128(0x4590_0000_0000_7000_8000_0000_0000_0002),
        other => panic!("unknown go account {other}"),
    }
}

fn go_revision(account: &str) -> Uuid {
    match account {
        GO_ACC_A => Uuid::from_u128(0x4590_0000_0000_7000_8000_0000_0000_0011),
        GO_ACC_B => Uuid::from_u128(0x4590_0000_0000_7000_8000_0000_0000_0012),
        other => panic!("unknown go account {other}"),
    }
}

async fn ensure_go_installation(pool: &PgPool, owner: Uuid) -> Uuid {
    let existing: Option<(Uuid, Uuid)> =
        sqlx::query_as("select restore_generation,owner_id from installation")
            .fetch_optional(pool)
            .await
            .unwrap();
    if let Some((restore, existing_owner)) = existing {
        assert_eq!(
            existing_owner, owner,
            "installation owner belongs to fixture"
        );
        return restore;
    }
    let restore = Uuid::now_v7();
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(restore)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    restore
}

async fn apply_named_go_declarations(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
) {
    let accounts = [GO_ACC_A, GO_ACC_B];
    let harnesses = ["opencode", "pi"];
    let sources = accounts
        .iter()
        .map(|account| GoSourceDeclaration {
            account: (*account).to_owned(),
            profile_id: go_profile(account).to_string(),
            binding_revision: go_revision(account).to_string(),
            source_state: GoSourceState::Ready as i32,
        })
        .collect();
    let mut launches = Vec::new();
    for harness in harnesses {
        for account in accounts {
            launches.push(GoLaunchDeclaration {
                harness: harness.to_owned(),
                account: account.to_owned(),
                profile_id: go_profile(account).to_string(),
                binding_revision: go_revision(account).to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![GO_MODEL.to_owned()],
                model_details: vec![GoLaunchModel {
                    model: GO_MODEL.to_owned(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                }],
            });
        }
    }
    let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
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
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        go_declarations::DeclarationOutcome::Applied { .. }
    ));
    tx.commit().await.unwrap();
}

async fn mark_named_pair(pool: &PgPool, owner: Uuid, machine: Uuid, account: &str) {
    let now = Utc::now();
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
    .bind(now)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
}

async fn set_go_permissions(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    auto: bool,
    delegates: bool,
) {
    let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
    let current = go_policy::load_account_permissions_in_tx(&mut tx, owner, account)
        .await
        .unwrap();
    go_policy::save_account_permissions_in_tx(
        &mut tx,
        owner,
        account,
        auto,
        delegates,
        current.revision,
        Utc::now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn publish_named_go_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    account: &str,
    usage: (u32, u32, u32),
) {
    let (five, weekly, monthly) = usage;
    let now = Utc::now();
    let auth = AuthenticatedConnection {
        machine_id: machine,
        connection_id: connection,
    };
    {
        let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            account,
            PollSource {
                machine_id: machine,
                profile_id: go_profile(account),
                binding_revision: go_revision(account),
            },
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    {
        let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
        sqlx::query(
            "update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2",
        )
        .bind(owner)
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
        go_usage::request_poll_in_tx(&mut tx, owner, account, now)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let started = {
        let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
        let started = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: owner,
                account: account.to_owned(),
                connection: auth,
                restore_generation: restore,
                reply_deadline: now + TimeDelta::seconds(60),
            },
            now,
        )
        .await
        .unwrap()
        {
            PollStart::Started(started) => started,
            other => panic!("expected started poll, got {other:?}"),
        };
        tx.commit().await.unwrap();
        started
    };
    let window = |percent: u32, reset: DateTime<Utc>| GoUsagePollWindow {
        status: GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    };
    let fetched = now;
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).unwrap(),
            rolling: Some(window(five, fetched + TimeDelta::minutes(2))),
            weekly: Some(window(weekly, fetched + TimeDelta::minutes(2))),
            monthly: Some(window(monthly, fetched + TimeDelta::minutes(2))),
        }),
        failure: None,
    };
    let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: auth,
            restore_generation: restore,
            hub_received_at: now,
            next_due_at: now + TimeDelta::seconds(300),
        },
        &reply,
    )
    .await
    .unwrap();
    assert!(matches!(recorded, RecordedPollReply::Published { .. }));
    tx.commit().await.unwrap();
}

async fn named_go_fx(
    pool: PgPool,
    config: SessionToolsConfig,
    a_usage: (u32, u32, u32),
    b_usage: (u32, u32, u32),
) -> (Fx, Uuid, Uuid) {
    let mut f = Fx::with_config(pool, config).await;
    catalog(
        &f.pool,
        f.machine,
        "pi",
        "pi",
        json!([model(GO_MODEL, &["medium", "high"])]),
    )
    .await;
    sqlx::query(
        "update conversations set title='Родитель',harness='opencode',model=$2,effort='medium',
           permission_mode='bypass',workdir='/tmp/w',memory_domain='personal',
           parent_conversation_id=null,spawn_depth=0 where id=$1",
    )
    .bind(f.parent)
    .bind(GO_MODEL)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update owners set spawn_whitelist=$2::jsonb,spawn_whitelist_revision=1 where id=$1",
    )
    .bind(f.owner)
    .bind(
        json!([
            {"harness":"opencode","model":GO_MODEL},
            {"harness":"pi","model":GO_MODEL},
        ])
        .to_string(),
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let registry = Registry::new(Default::default())
        .with_named_authority(Arc::new(PolicyNamedAuthority::new(PriceBook::default())));
    let session = testkit::fake_session(
        &registry,
        f.machine,
        &[
            "pilot_v1",
            "instructions_v1",
            "session_tools_v1",
            "go_execution_v1",
        ],
        true,
    );
    f.context.registry = registry.clone();
    f.session = Some(session);
    let connection = registry
        .connection_id(f.machine)
        .expect("named fixture connection");
    let restore = ensure_go_installation(&f.pool, f.owner).await;
    apply_named_go_declarations(&f.pool, f.owner, f.machine, connection, restore).await;
    for account in [GO_ACC_A, GO_ACC_B] {
        mark_named_pair(&f.pool, f.owner, f.machine, account).await;
        set_go_permissions(&f.pool, f.owner, account, true, true).await;
    }
    publish_named_go_snapshot(
        &f.pool, f.owner, f.machine, connection, restore, GO_ACC_A, a_usage,
    )
    .await;
    publish_named_go_snapshot(
        &f.pool, f.owner, f.machine, connection, restore, GO_ACC_B, b_usage,
    )
    .await;
    (f, connection, restore)
}

fn go_candidate(
    harness: &str,
    intent: Option<GoIntentInput>,
    preset: Option<&str>,
    exclude_workdirs: &[&str],
) -> Candidate {
    Candidate {
        harness: harness.to_owned(),
        model: GO_MODEL.to_owned(),
        effort: Some("medium".into()),
        levels: None,
        preset: preset.map(str::to_owned),
        nudge: None,
        exclude_workdirs: exclude_workdirs
            .iter()
            .map(|path| (*path).to_owned())
            .collect(),
        watchdog_minutes: None,
        go_intent: intent,
    }
}

async fn set_go_policy(f: &Fx, task_key: &str, candidates: Vec<Candidate>) {
    let policy = Policy {
        task_types: BTreeMap::from([(
            task_key.to_owned(),
            TaskType {
                title: "Named Go route".into(),
                candidates,
                preset: None,
                isolated: Some(false),
                expected_minutes: 60,
            },
        )]),
        providers: BTreeMap::from([(
            "opencode".to_owned(),
            ProviderThresholds {
                max_weekly_percent: Some(100.0),
                max_five_hour_percent: Some(100.0),
                max_monthly_percent: Some(100.0),
                max_weekly_fable_percent: None,
            },
        )]),
        unlimited_models: Vec::new(),
        max_parallel: BTreeMap::new(),
        unknown_limits: UnknownLimits::Allow,
    };
    let mut tx = canterlot_hub::db::begin(&f.pool).await.unwrap();
    routing::save_policy(&mut tx, f.owner, Some(&policy), None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn assert_named_pair(pool: &PgPool, child: Uuid, harness: &str, account: &str) {
    let chat: (String, String, Uuid, Uuid) = sqlx::query_as(
        "select harness,account,profile_id,current_binding_revision
           from go_chat_bindings where conversation_id=$1",
    )
    .bind(child)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        chat,
        (
            harness.to_owned(),
            account.to_owned(),
            go_profile(account),
            go_revision(account),
        )
    );
    let execution: (String, String, Uuid, Uuid) = sqlx::query_as(
        "select harness,account,profile_id,binding_revision
           from go_execution_bindings where conversation_id=$1
          order by created_at desc limit 1",
    )
    .bind(child)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        execution,
        (
            harness.to_owned(),
            account.to_owned(),
            go_profile(account),
            go_revision(account),
        )
    );
    let commands: Vec<(String, String, String, Uuid, Uuid)> = sqlx::query_as(
        "select b.kind,b.harness,b.account,b.profile_id,b.binding_revision
           from go_command_bindings b
           join commands c on c.id=b.command_id and c.conversation_id=b.conversation_id
          where b.conversation_id=$1 and b.kind in ('go_start','go_input')
          order by b.created_at",
    )
    .bind(child)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(commands.len() >= 2, "{commands:?}");
    for (kind, command_harness, command_account, profile, revision) in commands {
        assert!(
            matches!(kind.as_str(), "go_start" | "go_input"),
            "unexpected kind {kind}"
        );
        assert_eq!(
            (
                command_harness.as_str(),
                command_account.as_str(),
                profile,
                revision,
            ),
            (harness, account, go_profile(account), go_revision(account))
        );
    }
    let assignments: Vec<(String, String, String)> = sqlx::query_as(
        "select harness,subscription,account from quota_turn_assignments
          where conversation_id=$1 order by updated_at",
    )
    .bind(child)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(!assignments.is_empty());
    for (assignment_harness, subscription, assignment_account) in assignments {
        assert_eq!(
            (
                assignment_harness.as_str(),
                subscription.as_str(),
                assignment_account.as_str(),
            ),
            (harness, "opencode", account)
        );
    }
}

#[tokio::test]
async fn eleventh_spawn_queues_and_the_job_starts_it_with_one_note() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "rate", "{answer}");
    assert_eq!(answer["position"], 1, "{answer}");
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .contains("10 spawns in the last hour"),
        "{answer}"
    );
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();

    // Окно частоты освободилось: задание запускает элемент.
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let child = child.expect("child id");
    let (harness, model): (String, String) =
        sqlx::query_as("select harness,model from conversations where id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(harness, "opencode");
    assert_eq!(model, "opencode-go/beam-free");
    let notes = notes_for(&f.pool, f.parent).await;
    assert_eq!(notes.len(), 1, "exactly one note: {notes:?}");
    assert!(notes[0].contains("Queued spawn q-"), "{}", notes[0]);

    // ── Повтор вызова с тем же call_id возвращает тот же элемент ──
    fill_rate(&f.pool, f.parent).await;
    let call_id = Uuid::now_v7();
    let first = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    let second = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "queued", "{first}");
    assert_eq!(first["queue_id"], second["queue_id"]);
    assert_eq!(second["position"], 1);
}

/// «Кранч» родителя читается при создании ребёнка, а не при постановке в очередь.
#[tokio::test]
async fn a_queued_spawn_takes_the_parent_crunch_at_creation_not_at_enqueue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "update conversations set crunch_enabled=true,crunch_resume_text='Текст при постановке'
          where id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();

    // Родитель меняет «кранч», пока элемент ждёт.
    sqlx::query(
        "update conversations set crunch_enabled=true,crunch_resume_text='Текст к моменту старта'
          where id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let child = child.expect("child id");
    let (enabled, text): (bool, Option<String>) =
        sqlx::query_as("select crunch_enabled,crunch_resume_text from conversations where id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(enabled);
    assert_eq!(text.as_deref(), Some("Текст к моменту старта"));
}

#[tokio::test]
async fn spawn_cancel_answers_three_ways_and_refuses_another_parent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();

    let foreign = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let foreign_exec = canterlot_hub::executions::start(&f.pool, f.owner, foreign, Uuid::now_v7())
        .await
        .unwrap();
    let foreign_caller = Caller {
        owner_id: f.owner,
        conversation_id: foreign,
        execution_id: foreign_exec.execution_id,
        machine_id: f.machine,
        call_id: Uuid::now_v7(),
    };
    let refused = session_tools::call(
        &f.context,
        &foreign_caller,
        "spawn_queue.cancel",
        json!({"queue_id": queue_id}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, Code::NotParent);

    let cancelled = f
        .call("spawn_queue.cancel", json!({"queue_id": queue_id}))
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    let again = f
        .call("spawn_queue.cancel", json!({"queue_id": queue_id}))
        .await
        .unwrap();
    assert_eq!(again["status"], "already_cancelled");

    // Второй элемент встаёт в очередь, затем окно частоты освобождается.
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "queued", "{second}");
    let started_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, started_id).await;
    f.run_dequeue(started_id, Utc::now()).await;
    let answer = f
        .call("spawn_queue.cancel", json!({"queue_id": started_id}))
        .await
        .unwrap();
    assert_eq!(answer["status"], "already_started", "{answer}");
    assert!(answer["session_id"].is_string(), "{answer}");
}

#[tokio::test]
async fn spawn_cancel_withdraws_a_pending_approval_before_the_owner_decides() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let request = f.spawn_pending().await;
    let before = f.children().await;

    let answer = f
        .call("spawn_queue.cancel", json!({"queue_id": request}))
        .await
        .unwrap();
    assert_eq!(
        answer,
        json!({"status": "cancelled", "request_id": request})
    );

    let (state, winner): (String, Option<Uuid>) =
        sqlx::query_as("select state,winner_decision_id from requests where id=$1")
            .bind(request)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "closed_without_decision");
    assert!(winner.is_none());
    let event: Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='request_closed'
         order by id desc limit 1",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(event["request_id"], json!(request));
    assert_eq!(event["reason"], "cancelled");
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from requests where conversation_id=$1
           and state in ('open','decision_saved','decision_transmitting')",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0, "the owner has no pending card left");

    // Запоздавшее задание запуска не создаёт сессию по отозванному запросу.
    let outcome = f
        .run_job(json!({"action": "spawn", "request_id": request}))
        .await;
    assert!(
        matches!(outcome, JobOutcome::Done(ref value) if value["skipped"] == true),
        "{outcome:?}"
    );
    assert_eq!(f.children().await, before);

    let again = f
        .call("spawn_queue.cancel", json!({"queue_id": request}))
        .await
        .unwrap();
    assert_eq!(
        again,
        json!({"status": "already_cancelled", "request_id": request})
    );

    // ── Решение владельца уже принято: отмена не меняет его ──
    let request = f.spawn_pending().await;
    let decided = owner_decides(&f.pool, f.owner, f.parent, request, "owner-decided").await;
    assert!(
        matches!(decided, Ok(DecisionResult::Committed { .. })),
        "{decided:?}"
    );
    let before = f.children().await;
    let error = f
        .call("spawn_queue.cancel", json!({"queue_id": request}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::AlreadyDecided);
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(state, "decision_saved", "the owner's decision stays");
    let outcome = f
        .run_job(json!({"action": "spawn", "request_id": request}))
        .await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    assert_eq!(f.children().await, before + 1, "the session is created");

    // ── Чужой родитель и неизвестный номер отказаны, карточка остаётся ──
    let request = f.spawn_pending().await;
    let foreign = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let foreign_exec = canterlot_hub::executions::start(&f.pool, f.owner, foreign, Uuid::now_v7())
        .await
        .unwrap();
    let foreign_caller = Caller {
        owner_id: f.owner,
        conversation_id: foreign,
        execution_id: foreign_exec.execution_id,
        machine_id: f.machine,
        call_id: Uuid::now_v7(),
    };
    let refused = session_tools::call(
        &f.context,
        &foreign_caller,
        "spawn_queue.cancel",
        json!({"queue_id": request}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, Code::NotParent);
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(state, "open");
    let unknown = f
        .call("spawn_queue.cancel", json!({"queue_id": Uuid::now_v7()}))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, Code::NotParent);

    // ── Отмена и решение владельца: ровно один победитель ──
    let request = f.spawn_pending().await;
    let (cancel_result, decision_result) = tokio::join!(
        f.call("spawn_queue.cancel", json!({"queue_id": request})),
        owner_decides(&f.pool, f.owner, f.parent, request, "race-owner"),
    );
    let decision_result = decision_result.unwrap();
    let decision_won = matches!(&decision_result, DecisionResult::Committed { .. });
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    match cancel_result {
        Ok(answer) => {
            assert!(!decision_won, "{decision_result:?}");
            assert_eq!(answer["status"], "cancelled");
            assert_eq!(state, "closed_without_decision");
            assert!(
                matches!(
                    decision_result,
                    DecisionResult::AlreadyClosed { .. } | DecisionResult::Conflict { .. }
                ),
                "{decision_result:?}"
            );
        }
        Err(error) => {
            assert!(decision_won, "{decision_result:?}");
            assert_eq!(error.code, Code::AlreadyDecided);
            assert_eq!(state, "decision_saved");
        }
    }
}

/// Решение владельца тем же порядком блокировок, что у HTTP-обработчика.
async fn owner_decides(
    pool: &PgPool,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    key: &str,
) -> Result<DecisionResult, requests::RequestDomainError> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(parent)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("select id from conversations where id=$1 and owner_id=$2 for no key update")
        .bind(parent)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    let generation: i64 = sqlx::query_scalar("select generation from requests where id=$1")
        .bind(request)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let decision = DecisionPayload::Permission {
        behavior: PermissionBehavior::Allow,
        message: None,
    };
    let outcome =
        requests::save_decision_in_tx(&mut tx, parent, request, generation, &decision, key).await;
    tx.commit().await.unwrap();
    outcome
}

#[tokio::test]
async fn queue_false_returns_the_old_errors() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let error = f
        .call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b","queue":false}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::RateLimited);

    low_disk(&f.pool, f.machine).await;
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    let error = f
        .call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b","queue":false}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::MachineBusy, "{}", error.message);

    sqlx::query("delete from machine_metrics where machine_id=$1")
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn queue_full_at_twenty() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    for _ in 0..20 {
        sqlx::query(
            "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
             values($1,$2,$3,$4,'{}','rate',now())",
        )
        .bind(Uuid::now_v7())
        .bind(f.owner)
        .bind(f.parent)
        .bind(Uuid::now_v7())
        .execute(&f.pool)
        .await
        .unwrap();
    }
    fill_rate(&f.pool, f.parent).await;
    let error = f.spawn_direct().await.unwrap_err();
    assert_eq!(error.code, Code::SpawnQueueFull, "{}", error.message);
}

#[tokio::test]
async fn the_guard_queues_on_low_disk_and_only_names_visible_cleanup_candidates() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let cleanup = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/deepseek-v4.1-flash",
        "idle",
    )
    .await;
    sqlx::query("update conversations set title='T3',worktree=$2 where id=$1")
        .bind(cleanup)
        .bind(json!({"path":"/data/worktrees/t3","branch":"canterlot/t3","state":"active"}))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update conversation_derived set activity_state='idle',activity_since=now()-interval '3 hours' where conversation_id=$1")
        .bind(cleanup)
        .execute(&f.pool)
        .await
        .unwrap();
    low_disk(&f.pool, f.machine).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "resources", "{answer}");
    let detail = answer["detail"].as_str().unwrap();
    assert!(detail.contains("disk 12 GB free < 30 GB"), "{detail}");
    assert!(
        detail.contains("T3 idle 3 h: session_accept frees their worktrees and target dirs"),
        "{detail}"
    );

    let preview = f
        .call("routing.preview", json!({"task_type":"bugfix"}))
        .await
        .unwrap();
    assert_eq!(preview["guard"]["blocked"], true, "{preview}");
    assert_eq!(preview["guard"]["stale"], false, "{preview}");

    // ── Подсказка стража называет только видимые вызывающему сессии ──
    stale_worktree(&f.pool, f.parent, "T3").await;
    let work = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let domains: Vec<Option<String>> =
        sqlx::query_scalar("select memory_domain from conversations where id=any($1) order by 1")
            .bind([f.parent, work])
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(domains, [Some("personal".into()), Some("work".into())]);
    stale_worktree(&f.pool, work, "ACME: биллинг").await;
    low_disk(&f.pool, f.machine).await;
    let answer = f.spawn_direct().await.unwrap();
    let detail = answer["detail"].as_str().unwrap();
    assert!(detail.contains("T3 idle 3 h"), "{detail}");
    assert!(!detail.contains("ACME"), "{detail}");
    // Делегат того же домена: чужие потомки ему не видны, своих у него нет.
    let delegate = stale_worktree(&f.pool, f.parent, "T4").await;
    let mut conn = f.pool.acquire().await.unwrap();
    let verdict = canterlot_hub::session_tools::guard::check_in_tx(
        &mut conn,
        f.owner,
        f.machine,
        Some(delegate),
        &f.context.guards,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        verdict.detail.as_deref(),
        Some("disk 12 GB free < 30 GB."),
        "{verdict:?}"
    );
    // Владелец видит всё: его экран маршрута получает полный список.
    let verdict = canterlot_hub::session_tools::guard::check_in_tx(
        &mut conn,
        f.owner,
        f.machine,
        None,
        &f.context.guards,
        Utc::now(),
    )
    .await
    .unwrap();
    let detail = verdict.detail.unwrap();
    assert!(detail.contains("T3") && detail.contains("ACME"), "{detail}");

    // ── Просроченное показание метрик: страж видит его старым, но не занятым ──
    let old = Utc::now() - chrono::TimeDelta::minutes(10);
    let metrics = canterlot_proto::worker::v1::MachineMetrics {
        machine_time_ms: old.timestamp_millis() as u64,
        cpu_cores: 4,
        cpu_permille: 50,
        mem_total_bytes: 16_000_000_000,
        mem_available_bytes: 12_000_000_000,
        disks: vec![canterlot_proto::worker::v1::DiskUsage {
            label: "data".into(),
            total_bytes: 100_000_000_000,
            free_bytes: 90_000_000_000,
        }],
        load1_centi: 40,
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_metrics(
        &f.pool,
        f.owner,
        f.machine,
        &metrics,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let verdict = canterlot_hub::session_tools::guard::check_in_tx(
        &mut conn,
        f.owner,
        f.machine,
        None,
        &Default::default(),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(
        verdict.stale,
        "a delayed sample must not look fresh: {verdict:?}"
    );
    assert!(!verdict.blocked());
}

/// Делегат с неубранной рабочей копией, простаивающий три часа.
async fn stale_worktree(pool: &PgPool, parent: Uuid, title: &str) -> Uuid {
    let id = child_of(
        pool,
        parent,
        "opencode",
        "opencode-go/deepseek-v4.1-flash",
        "idle",
    )
    .await;
    sqlx::query("update conversations set title=$2,worktree=$3 where id=$1")
        .bind(id)
        .bind(title)
        .bind(json!({"path":"/data/worktrees/x","branch":"canterlot/x","state":"active"}))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "update conversation_derived set activity_since=now()-interval '3 hours'
          where conversation_id=$1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Подсказка стража называет только сессии, которые вызывающий видит и может принять: чужой
/// домен памяти для агента не существует, а делегат не видит чужих потомков.
#[tokio::test]
async fn start_now_bypasses_the_guard_but_not_the_whitelist() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    low_disk(&f.pool, f.machine).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
    assert!(started.session_id.is_some(), "{started:?}");

    // Второй элемент встаёт в очередь при низком диске, затем пара пропадает из
    // белого списка: «Запустить сейчас» не обходит список.
    let queued = f.spawn_direct().await.unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
        .bind(f.owner)
        .bind(json!([{"harness":"claude_code","model":"opus[1m]"}]))
        .execute(&f.pool)
        .await
        .unwrap();
    let refused = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(refused.status, "failed", "{refused:?}");
    let refusal = refused.refusal.expect("structured refusal");
    assert_eq!(refusal.code, spawn_queue::SpawnRefusalCode::NotInWhitelist);
    assert_eq!(refusal.state, "failed");
    assert!(!refusal.message.is_empty());
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "failed");
    assert!(
        notes_for(&f.pool, f.parent)
            .await
            .iter()
            .any(|note| note.contains("not_in_whitelist")),
        "failure note"
    );
}

#[tokio::test]
async fn abandon_fails_the_item_and_frees_the_next() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let first = f.spawn_direct().await.unwrap();
    let first_id: Uuid = serde_json::from_value(first["queue_id"].clone()).unwrap();
    let second = f.spawn_direct().await.unwrap();
    let second_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    jobs::abandon_in_tx(
        &mut tx,
        f.owner,
        Some(f.parent),
        &json!({"action":"spawn_dequeue","queue_id":first_id}),
        Utc::now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, first_id).await;
    assert_eq!(state, "failed");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, second_id).await;
    assert_eq!(state, "queued");

    // Следующий элемент запускается тем же путём, что и обычно.
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, second_id).await;
    let outcome = f.run_dequeue(second_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, second_id).await;
    assert_eq!(state, "started");
}

#[tokio::test]
async fn parent_stop_cancels_items_with_a_note() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    // Очередь ведёт делегированная сессия: её и останавливает прямой родитель.
    let target = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    canterlot_hub::executions::start(&f.pool, f.owner, target, Uuid::now_v7())
        .await
        .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,'{\"chain_depth\":1,\"args\":{\"brief\":\"b\"}}','rate',now())",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(target)
    .bind(Uuid::now_v7())
    .execute(&f.pool)
    .await
    .unwrap();
    let stopped = f
        .call("sessions.stop", json!({"session_id": target}))
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopping", "{stopped}");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "cancelled");
    let notes: Vec<String> = sqlx::query_scalar(
        "select payload->>'text' from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note'",
    )
    .bind(target)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert!(
        notes.iter().any(|note| note.contains("queued spawn")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn policy_change_while_waiting_is_recomputed() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}},
            "max_parallel": {"opencode/opencode-go/deepseek-v4.1-flash": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let busy = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/deepseek-v4.1-flash",
        "working",
    )
    .await;
    let queued = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"Почини"}),
        )
        .await
        .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "concurrency", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();

    // Политика сменилась: первым идёт beam-free, а занятый исполнитель освободился.
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"},
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "update conversation_derived set activity_state='stopped' where conversation_id=$1",
    )
    .bind(busy)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(child.unwrap())
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(model, "opencode-go/beam-free");
}

#[tokio::test]
async fn two_spawns_racing_for_the_last_slot_start_one_and_queue_one() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let args = json!({"route":{"task_type":"bugfix"},"brief":"Почини"});
    let first_caller = f.caller();
    let second_caller = f.caller();
    let first = session_tools::call(&f.context, &first_caller, "sessions.spawn", args.clone());
    let second = session_tools::call(&f.context, &second_caller, "sessions.spawn", args);
    let (first, second) = tokio::join!(first, second);
    let statuses = [
        first.unwrap()["status"].clone(),
        second.unwrap()["status"].clone(),
    ];
    assert!(
        statuses.iter().any(|status| status == "started"),
        "{statuses:?}"
    );
    assert!(
        statuses.iter().any(|status| status == "queued"),
        "{statuses:?}"
    );
}

#[tokio::test]
async fn sessions_list_reports_waiting_spawns() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued");
    let list = f.call("sessions.list", json!({})).await.unwrap();
    assert_eq!(list["queued_spawns"]["count"], 1, "{list}");
    assert!(list["queued_spawns"]["nearest"].is_string(), "{list}");
}

#[tokio::test]
async fn no_tool_writes_policy_or_whitelist_or_modes() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let snapshot = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("select string_agg(o::text,',' order by id) from owners o")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = snapshot(f.pool.clone()).await;
    for tool in TOOLS {
        for args in [
            json!({}),
            json!({"queue_id": Uuid::now_v7()}),
            json!({"policy":null,"revision":99}),
        ] {
            let _ = session_tools::call(&f.context, &f.caller(), tool, args).await;
        }
    }
    assert_eq!(snapshot(f.pool.clone()).await, before);
}

async fn queue_seed(pool: &PgPool, _machine: Uuid, parent: Uuid, owner: Uuid, state: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before,state,result)
         values($1,$2,$3,$4,'{\"chain_depth\":0,\"args\":{\"brief\":\"b\"}}','rate',now(),$5,$6)",
    )
    .bind(id)
    .bind(owner)
    .bind(parent)
    .bind(Uuid::now_v7())
    .bind(state)
    .bind(if state == "started" {
        json!({"code": null})
    } else {
        Value::Null
    })
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn http_lists_and_cancels_and_the_snapshot_carries_the_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    let queue_id = queue_seed(&pool, machine, parent, owner, "queued").await;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();

    let list = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{parent}/spawn-queue"),
            None,
            None,
        )
        .await;
    assert_eq!(list.status, 200, "{:?}", list.body);
    assert_eq!(list.json::<Value>()["items"][0]["id"], queue_id.to_string());

    let snapshot = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{parent}/snapshot?history_limit=10"),
            None,
            None,
        )
        .await;
    assert_eq!(snapshot.status, 200, "{:?}", snapshot.body);
    assert_eq!(
        snapshot.json::<Value>()["data"]["spawn_queue"][0]["id"],
        queue_id.to_string()
    );

    let path = format!("/api/v1/conversations/{parent}/spawn-queue/{queue_id}");
    let cancelled = client
        .send(Method::DELETE, &path, Some("cancel-queue"), None)
        .await;
    assert_eq!(cancelled.status, 200, "{:?}", cancelled.body);
    assert_eq!(cancelled.json::<Value>()["status"], "cancelled");
    // Повтор с тем же ключом отвечает сохранённым ответом.
    let again = client
        .send(Method::DELETE, &path, Some("cancel-queue"), None)
        .await;
    assert_eq!(again.status, 200);
    assert_eq!(again.json::<Value>()["status"], "cancelled");

    let started = queue_seed(&pool, machine, parent, owner, "started").await;
    let missing = client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{parent}/spawn-queue/{started}"),
            Some("cancel-started"),
            None,
        )
        .await;
    assert_eq!(missing.status, 200);
    assert_eq!(missing.json::<Value>()["status"], "already_started");

    let unknown = client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{parent}/spawn-queue/{}/start-now",
                Uuid::now_v7()
            ),
            Some("start-unknown"),
            None,
        )
        .await;
    assert_eq!(unknown.status, 404, "{:?}", unknown.body);
}

#[tokio::test]
async fn trash_cancels_waiting_spawns() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    let queue_id = queue_seed(&pool, machine, parent, owner, "queued").await;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let trashed = client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{parent}"),
            Some("trash-queue"),
            None,
        )
        .await;
    assert_eq!(trashed.status, 204, "{:?}", trashed.body);
    let (state, _reason, _detail, _child, _not_before) = queue_row(&pool, queue_id).await;
    assert_eq!(state, "cancelled");
}

#[tokio::test]
async fn a_blocked_head_does_not_hold_a_ready_later_item() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {
                "slow": {"title": "Медленный", "candidates": [
                    {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
                ]},
                "fast": {"title": "Быстрый", "candidates": [
                    {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
                ]}
            },
            "providers": {"opencode": {"max_weekly_percent": 95}},
            "unlimited_models": ["opencode-go/beam-free"]
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,weekly_resets_at)
         values('opencode',990,now(),now()+interval '4 hours') on conflict(provider,account) do update
         set weekly_used_permille=990,weekly_observed_at=now(),weekly_resets_at=now()+interval '4 hours'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let insert = |id: Uuid, route: &str, created: DateTime<Utc>| {
        let query = sqlx::query(
            "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before,created_at)
             values($1,$2,$3,$4,$5,'limits',now(),$6)",
        );
        (id, query, route.to_owned(), created)
    };
    let slow = Uuid::now_v7();
    let fast = Uuid::now_v7();
    for (id, query, route, created) in [
        insert(slow, "slow", Utc::now() - chrono::TimeDelta::minutes(2)),
        insert(fast, "fast", Utc::now() - chrono::TimeDelta::minutes(1)),
    ] {
        query
            .bind(id)
            .bind(f.owner)
            .bind(f.parent)
            .bind(Uuid::now_v7())
            .bind(json!({"chain_depth":0,"args":{"route":{"task_type":route},"brief":"b"}}))
            .bind(created)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let outcome = f.run_dequeue(fast, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (slow_state, _r, _d, _c, _n) = queue_row(&f.pool, slow).await;
    assert_eq!(slow_state, "queued", "blocked head stays queued");
    let (fast_state, _r, _d, child, _n) = queue_row(&f.pool, fast).await;
    assert_eq!(fast_state, "started");
    let model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(child.unwrap())
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(model, "opencode-go/beam-free");
}

/// Политика с единственным кандидатом opencode и показание недели за прошедшим
/// сбросом: маршрут либо пропускает его (allow), либо считает лимит неизвестным (skip).
async fn past_reset_limits_fixture(f: &Fx, unknown: &str) -> Uuid {
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}},
            "providers": {"opencode": {"max_weekly_percent": 95}},
            "unknown_limits": unknown
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,weekly_resets_at)
         values('opencode',960,now(),now()-interval '1 minute')
         on conflict(provider,account) do update set weekly_used_permille=960,weekly_observed_at=now(),
           weekly_resets_at=now()-interval '1 minute'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'limits',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"route":{"task_type":"bugfix"},"brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    queue_id
}

#[tokio::test]
async fn a_past_reset_reading_starts_or_queues_the_spawn() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let queue_id = past_reset_limits_fixture(&f, "allow").await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());

    // ── Неизвестный лимит: элемент остаётся в очереди, а не падает ──
    let queue_id = past_reset_limits_fixture(&f, "skip").await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, reason, _detail, child, not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "queued", "a past reset is not a terminal failure");
    assert_eq!(reason, "limits");
    assert!(child.is_none());
    assert!(not_before > Utc::now());

    // ── И первый запуск при неизвестном лимите тоже встаёт в очередь ──
    past_reset_limits_fixture(&f, "skip").await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "limits", "{answer}");
}

#[tokio::test]
async fn a_blocked_item_is_rescheduled_and_the_tick_returns() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    low_disk(&f.pool, f.machine).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into scheduled_jobs(id,owner_id,conversation_id,kind,run_at,payload)
         values($1,$2,$3,'session_task',now()-interval '1 second',$4)",
    )
    .bind(Uuid::now_v7())
    .bind(f.owner)
    .bind(f.parent)
    .bind(json!({"action":"spawn_dequeue","queue_id":queue_id}))
    .execute(&f.pool)
    .await
    .unwrap();
    let scheduler = Scheduler::new(
        f.pool.clone(),
        Dispatcher::channel().0,
        SchedulerConfig::default(),
    )
    .with_limits(f.context.registry.clone(), LimitsConfig::default())
    .with_session_tools((*f.context.config).clone())
    .with_orchestrator(&Default::default());
    let tick = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        scheduler.tick(Utc::now()),
    )
    .await;
    assert!(tick.is_ok(), "the scheduler tick must return, not spin");
    tick.unwrap().unwrap();
    let (state, not_before, attempts): (String, DateTime<Utc>, i32) =
        sqlx::query_as("select state,not_before,attempts from spawn_queue where id=$1")
            .bind(queue_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "queued");
    assert!(attempts >= 1);
    assert!(not_before > Utc::now() - chrono::TimeDelta::seconds(5));
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='session_task' and state='pending'
            and payload->>'action'='spawn_dequeue'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(pending <= 1, "bounded jobs, got {pending}");
}

#[tokio::test]
async fn a_queued_start_publishes_attributes_from_a_separate_job() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let (_state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    let child = child.expect("child");
    // Обновление атрибутов идёт отдельным заданием: порядок счётчиков событий
    // не переворачивается внутри транзакции создания сессии.
    let payload: Option<Value> = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where conversation_id=$1 and state='pending' and payload->>'action'='spawn_attributes'",
    )
    .bind(f.parent)
    .fetch_optional(&f.pool)
    .await
    .unwrap();
    let payload = payload.expect("attribute job");
    assert_eq!(payload["conversation_id"], child.to_string());
    let job = ClaimedJob {
        id: Uuid::now_v7(),
        kind: JobKind::SessionTask,
        owner_id: f.owner,
        conversation_id: Some(f.parent),
        run_at: Utc::now(),
        payload: payload.clone(),
        attempts: 0,
    };
    let thresholds = Thresholds::from(&ActivityConfig::default());
    let mut tx = f.pool.begin().await.unwrap();
    jobs::run_in_tx(
        &mut tx,
        &job,
        Utc::now(),
        Uuid::now_v7(),
        Some(&f.context.registry),
        &f.context.settle,
        &thresholds,
        None,
        None,
        &canterlot_hub::config::LimitsConfig::default(),
        std::time::Duration::from_secs(60),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let updated: bool = sqlx::query_scalar(
        "select exists(select 1 from events
          where scope='conversation:'||$1::text and kind='conversation_updated')",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(updated, "attributes published after the separate job");
}

#[tokio::test]
async fn start_now_expires_a_past_item() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query("update spawn_queue set expires_at=now()-interval '1 second' where id=$1")
        .bind(queue_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let outcome = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(outcome.status, "expired", "{outcome:?}");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "expired");
    assert!(
        notes_for(&f.pool, f.parent)
            .await
            .iter()
            .any(|note| note.contains("expired")),
        "expiry note"
    );

    // ── Срок вышел до прохода: задание из базы (как после перезапуска) истекает ──
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query("update spawn_queue set expires_at=now()-interval '1 second',not_before=now()-interval '1 second' where id=$1")
        .bind(queue_id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "expired");
    let notes = notes_for(&f.pool, f.parent).await;
    assert!(
        notes.iter().any(|note| note.contains("expired")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn http_start_now_commits_a_permanent_failure_and_its_note() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now())",
    )
    .bind(queue_id)
    .bind(owner)
    .bind(parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"nope","brief":"b"}}))
    .execute(&pool)
    .await
    .unwrap();
    // Воркер подключён: неизвестный харнесс — постоянный отказ, а не потеря связи.
    let registry = deps.registry.clone();
    let _session = testkit::fake_session(&registry, machine, &CAPABILITIES, true);
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let path = format!("/api/v1/conversations/{parent}/spawn-queue/{queue_id}/start-now");
    let first = client
        .send(Method::POST, &path, Some("start-fail"), None)
        .await;
    assert_eq!(first.status, 409, "{:?}", first.body);
    let (state, _reason, _detail, _child, _not_before) = queue_row(&pool, queue_id).await;
    assert_eq!(state, "failed", "the terminal transition is committed");
    let note: bool = sqlx::query_scalar(
        "select exists(select 1 from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note'
            and payload->>'text' like '%harness_unknown%')",
    )
    .bind(parent)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(note, "the failure note is committed");
    let replay = client
        .send(Method::POST, &path, Some("start-fail"), None)
        .await;
    assert_eq!(replay.status, 409);
    let replay = replay.json::<Value>();
    assert_structured_refusal(&replay, "harness_unknown", "failed");
}

fn assert_structured_refusal(body: &Value, code: &str, state: &str) {
    let details = &body["error"]["details"];
    let reason = details["reason"].as_str().expect("details.reason");
    assert!(
        canterlot_hub::http::error::ErrorReason::parse(reason).is_some(),
        "details.reason stays an ErrorReason enum: {body}"
    );
    assert_eq!(reason, "spawn_refused", "{body}");
    let refusal = &details["spawn_refusal"];
    assert_eq!(refusal["code"], code, "{body}");
    assert_eq!(refusal["state"], state, "{body}");
    assert!(
        refusal["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "the refusal carries a message: {body}"
    );
}

#[tokio::test]
async fn http_start_now_refusal_is_structured_for_the_whitelist() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    testkit::seed_catalog(&pool, machine).await;
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations set harness='synthetic',permission_mode='bypass',
           model='synthetic-small' where id=$1",
    )
    .bind(parent)
    .execute(&pool)
    .await
    .unwrap();
    // Пара синтетического харнесса не входит во встроенный белый список владельца.
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now())",
    )
    .bind(queue_id)
    .bind(owner)
    .bind(parent)
    .bind(Uuid::now_v7())
    .bind(json!({
        "chain_depth": 0,
        "args": {"harness": "synthetic", "model": "synthetic-small", "brief": "b"}
    }))
    .execute(&pool)
    .await
    .unwrap();
    let registry = deps.registry.clone();
    let _session = testkit::fake_session(&registry, machine, &CAPABILITIES, true);
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let path = format!("/api/v1/conversations/{parent}/spawn-queue/{queue_id}/start-now");
    let refused = client
        .send(Method::POST, &path, Some("start-whitelist"), None)
        .await;
    assert_eq!(refused.status, 409, "{:?}", refused.body);
    let body = refused.json::<Value>();
    assert_structured_refusal(&body, "not_in_whitelist", "failed");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&pool, queue_id).await;
    assert_eq!(state, "failed", "the refusal is committed");

    // Повтор читает исход из `result`: причина остаётся той же структурой.
    let replay = client
        .send(Method::POST, &path, Some("start-whitelist-replay"), None)
        .await;
    assert_eq!(replay.status, 409);
    assert_structured_refusal(&replay.json::<Value>(), "not_in_whitelist", "failed");
}

#[tokio::test]
async fn spawn_after_stop_is_refused_and_does_not_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let target = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    let execution = canterlot_hub::executions::start(&f.pool, f.owner, target, Uuid::now_v7())
        .await
        .unwrap();
    let stopped = f
        .call("sessions.stop", json!({"session_id": target}))
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopping", "{stopped}");
    let caller = Caller {
        owner_id: f.owner,
        conversation_id: target,
        execution_id: execution.execution_id,
        machine_id: f.machine,
        call_id: Uuid::now_v7(),
    };
    let error = session_tools::call(
        &f.context,
        &caller,
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, Code::ConversationClosed, "{}", error.message);
    let queued: i64 = sqlx::query_scalar("select count(*) from spawn_queue where parent_id=$1")
        .bind(target)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn dequeue_cancels_items_of_a_stopped_parent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let target = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    canterlot_hub::executions::start(&f.pool, f.owner, target, Uuid::now_v7())
        .await
        .unwrap();
    f.call("sessions.stop", json!({"session_id": target}))
        .await
        .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'rate',now())",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(target)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":1,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    f.run_dequeue_for(target, queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "cancelled");
    assert!(child.is_none());
}

#[tokio::test]
async fn a_disconnected_machine_keeps_an_isolated_item_queued() {
    let pool = canterlot_hub::testkit::db().await;
    let mut f = Fx::new(pool).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({
        "chain_depth": 0,
        "args": {
            "harness": "opencode",
            "model": "opencode-go/beam-free",
            "brief": "b",
            "isolated": true
        }
    }))
    .execute(&f.pool)
    .await
    .unwrap();
    // Воркер отключился до первого тика после перезапуска хаба.
    f.session.take();
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(
        state, "queued",
        "connectivity loss is not a permanent failure"
    );
    assert!(child.is_none());

    // Воркер вернулся: тот же элемент запускается.
    f.session = Some(testkit::fake_session(
        &f.context.registry,
        f.machine,
        &CAPABILITIES,
        true,
    ));
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}

#[tokio::test]
async fn wake_jobs_name_the_head_and_a_sweep_job_recovers_on_abandon() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'rate',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    spawn_queue::wake_in_tx(&mut tx, f.owner, f.parent, Utc::now(), None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let payload: Value = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where conversation_id=$1 and state='pending' and payload->>'action'='spawn_dequeue'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(payload["queue_id"], queue_id.to_string());

    // Задание-обход без queue_id исчерпало попытки: элемент остаётся, но задание
    // на него снова появляется.
    sqlx::query("delete from scheduled_jobs where conversation_id=$1")
        .bind(f.parent)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    jobs::abandon_in_tx(
        &mut tx,
        f.owner,
        Some(f.parent),
        &json!({"action":"spawn_dequeue"}),
        Utc::now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (state, _r, _d, _c, _n) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "queued");
    let recovered: bool = sqlx::query_scalar(
        "select exists(select 1 from scheduled_jobs
          where conversation_id=$1 and state='pending' and payload->>'action'='spawn_dequeue'
            and payload->>'queue_id'=$2)",
    )
    .bind(f.parent)
    .bind(queue_id.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(recovered, "a sweep job is recreated");
}

#[tokio::test]
async fn approval_cards_still_count_toward_the_hourly_limit() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
        .bind(f.owner)
        .bind(json!([{"harness":"opencode","model":"opencode-go/beam-free"}]))
        .execute(&f.pool)
        .await
        .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let error = f
        .call(
            "sessions.spawn",
            json!({"harness":"claude_code","model":"opus[1m]","brief":"b"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::RateLimited, "{}", error.message);
    let cards: i64 = sqlx::query_scalar(
        "select count(*) from requests where conversation_id=$1 and kind='spawn_approval'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(cards, 0, "a rate-limited parent cannot grow cards");
}

#[tokio::test]
async fn a_stopped_delegate_with_a_queued_input_frees_its_slot() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let stopped = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "stopped",
    )
    .await;
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}','completed')",
    )
    .bind(command)
    .bind(f.machine)
    .bind(stopped)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
         values($1,$2,$3,1,'held-queued','[]','queued',$4,now())",
    )
    .bind(Uuid::now_v7())
    .bind(stopped)
    .bind(f.owner)
    .bind(command)
    .execute(&f.pool)
    .await
    .unwrap();
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(
        answer["status"], "started",
        "a stopped session must not hold the slot: {answer}"
    );
}

#[tokio::test]
async fn start_now_ignores_unknown_limits() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "unknown_limits": "skip"
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("delete from provider_limits")
        .execute(&f.pool)
        .await
        .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

async fn stale_metrics(pool: &PgPool, owner: Uuid, machine: Uuid) {
    let old = Utc::now() - chrono::TimeDelta::minutes(10);
    let metrics = canterlot_proto::worker::v1::MachineMetrics {
        machine_time_ms: old.timestamp_millis() as u64,
        cpu_cores: 4,
        cpu_permille: 50,
        mem_total_bytes: 16_000_000_000,
        mem_available_bytes: 12_000_000_000,
        disks: vec![canterlot_proto::worker::v1::DiskUsage {
            label: "data".into(),
            total_bytes: 100_000_000_000,
            free_bytes: 12_000_000_000,
        }],
        load1_centi: 40,
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_metrics(pool, owner, machine, &metrics, Uuid::now_v7())
        .await
        .unwrap();
}

#[tokio::test]
async fn the_start_answer_and_the_queue_note_mark_stale_metrics() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    stale_metrics(&f.pool, f.owner, f.machine).await;
    let call_id = Uuid::now_v7();
    let first = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "started", "{first}");
    assert_eq!(first["machine_metrics"], "stale", "{first}");
    let replay = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    assert_eq!(replay, first, "transport replay stays byte-identical");

    // ── Запуск из очереди тоже помечает просроченные метрики запиской ──
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let notes = notes_for(&f.pool, f.parent).await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("Machine metrics are stale")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn queue_views_name_the_future_session() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let direct = f
        .call(
            "sessions.spawn",
            json!({
                "harness":"opencode","model":"opencode-go/beam-free","brief":"b",
                "title":"Прямой запуск"
            }),
        )
        .await
        .unwrap();
    let direct_id: Uuid = serde_json::from_value(direct["queue_id"].clone()).unwrap();
    let mut conn = f.pool.acquire().await.unwrap();
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == direct_id).unwrap();
    assert_eq!(view.title.as_deref(), Some("Прямой запуск"));
    assert_eq!(view.harness.as_deref(), Some("opencode"));
    assert_eq!(view.model.as_deref(), Some("opencode-go/beam-free"));
    assert_eq!(view.task_type, None);
    assert_eq!(view.child_id, None);

    // Окно частоты свободно, но слот занят: маршрут даёт тип задачи и уровень.
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    let routed = f
        .call(
            "sessions.spawn",
            json!({
                "route":{"task_type":"bugfix","level":"high"},"brief":"b",
                "title":"Маршрут"
            }),
        )
        .await
        .unwrap();
    assert_eq!(routed["status"], "queued", "{routed}");
    let routed_id: Uuid = serde_json::from_value(routed["queue_id"].clone()).unwrap();
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == routed_id).unwrap();
    assert_eq!(view.title.as_deref(), Some("Маршрут"));
    assert_eq!(view.task_type.as_deref(), Some("bugfix"));
    assert_eq!(view.level.as_deref(), Some("high"));
    assert_eq!(view.harness, None, "routed pair is unknown until start");
    assert_eq!(view.model, None);
    assert_eq!(view.child_id, None);

    // Остановим занятого, запустим маршрутный элемент: child_id появляется.
    sqlx::query("update conversation_derived set activity_state='stopped' where conversation_id in (select id from conversations where parent_conversation_id=$1 and title is not null)")
        .bind(f.parent)
        .execute(&f.pool)
        .await
        .unwrap();
    make_due(&f.pool, routed_id).await;
    f.run_dequeue(routed_id, Utc::now()).await;
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == routed_id).unwrap();
    assert!(view.child_id.is_some(), "{view:?}");
}

#[tokio::test]
async fn queued_spawn_accepts_flat_route() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    let nested = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix","level":"high"},"brief":"b"}),
        )
        .await
        .unwrap();
    let flat = f
        .call(
            "sessions.spawn",
            json!({"route":"bugfix","level":"high","brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(flat["status"], "queued", "{flat}");
    let nested_id: Uuid = serde_json::from_value(nested["queue_id"].clone()).unwrap();
    let flat_id: Uuid = serde_json::from_value(flat["queue_id"].clone()).unwrap();
    // Очередь хранит маршрут в прежней вложенной форме для обеих записей.
    let expected = json!({"task_type": "bugfix", "level": "high"});
    assert_eq!(queue_args(&f.pool, nested_id).await["route"], expected);
    assert_eq!(queue_args(&f.pool, flat_id).await["route"], expected);

    let mut conn = f.pool.acquire().await.unwrap();
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == flat_id).unwrap();
    assert_eq!(view.task_type.as_deref(), Some("bugfix"));
    assert_eq!(view.level.as_deref(), Some("high"));

    // Освободим слот: короткая форма доезжает из очереди тем же путём.
    sqlx::query(
        "update conversation_derived set activity_state='stopped'
          where conversation_id in (select id from conversations where parent_conversation_id=$1)",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, flat_id).await;
    f.run_dequeue(flat_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, flat_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some(), "flat route started a session");
}

async fn plan_task(pool: &PgPool, parent: Uuid, number: i32) -> (String, Option<Uuid>) {
    sqlx::query_as(
        "select state,executor_conversation_id from plan_tasks
         where orchestrator_conversation_id=$1 and number=$2",
    )
    .bind(parent)
    .bind(number)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_queued_spawn_links_its_plan_task_only_at_start() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.call(
        "plan.add",
        json!({"tasks": [{"title": "Парсер"}, {"title": "Тесты"}]}),
    )
    .await
    .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let spawn = |number: i64| {
        f.call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b","plan_task":number}),
        )
    };
    let first = spawn(1).await.unwrap();
    assert_eq!(first["status"], "queued", "{first}");
    assert!(
        first["hint"]
            .as_str()
            .unwrap()
            .contains("Plan task #1 is linked when the session starts"),
        "{first}"
    );
    let second = spawn(2).await.unwrap();
    assert_eq!(
        plan_task(&f.pool, f.parent, 1).await,
        ("waiting".into(), None)
    );
    // Задачу №2 закрыли, пока запуск ждал: он стартует без связи и не падает.
    f.call("plan.update", json!({"number": 2, "state": "done"}))
        .await
        .unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    for answer in [&first, &second] {
        let id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
        make_due(&f.pool, id).await;
        let outcome = f.run_dequeue(id, Utc::now()).await;
        assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    }
    let first_id: Uuid = serde_json::from_value(first["queue_id"].clone()).unwrap();
    let second_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let child1 = queue_row(&f.pool, first_id).await.3.expect("started");
    let child2 = queue_row(&f.pool, second_id)
        .await
        .3
        .expect("started anyway");
    assert_eq!(
        plan_task(&f.pool, f.parent, 1).await,
        ("in_progress".into(), Some(child1))
    );
    assert_eq!(plan_task(&f.pool, f.parent, 2).await, ("done".into(), None));
    let notes = notes_for(&f.pool, f.parent).await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("Linked to plan task #1")),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains(&child2.to_string())
                && note.contains("Plan task #2 was closed")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn start_now_takes_the_queue_before_the_parent_row() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    low_disk(&f.pool, f.machine).await;
    let queued = f.spawn_direct().await.unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    // Продолжение родителя держит его очередь и затем правит строку разговора.
    let mut resume = f.pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(f.parent)
        .execute(&mut *resume)
        .await
        .unwrap();
    let (started, ()) = tokio::join!(f.runtime_call(queue_id, true), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists(select 1 from pg_stat_activity
                      where datname=current_database() and wait_event_type='Lock'
                        and query like '%queue_state%')",
                )
                .fetch_one(&f.pool)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("start_now waits for the parent's queue");
        // Ожидая очередь, «Запустить сейчас» ещё не держит строку родителя.
        sqlx::query("select id from conversations where id=$1 for no key update nowait")
            .bind(f.parent)
            .execute(&mut *resume)
            .await
            .expect("the parent row must be free while start_now waits for the queue");
        resume.rollback().await.unwrap();
    });
    let started = started.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

fn no_stagger() -> SessionToolsConfig {
    SessionToolsConfig {
        spawn_stagger: std::time::Duration::ZERO,
        ..Default::default()
    }
}

fn staggered() -> SessionToolsConfig {
    SessionToolsConfig {
        spawn_stagger: std::time::Duration::from_secs(20),
        ..Default::default()
    }
}

#[tokio::test]
async fn working_children_limit_queues_the_seventh_and_idle_frees_it() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    let mut working = Vec::new();
    for _ in 0..6 {
        working.push(
            child_of(
                &f.pool,
                f.parent,
                "opencode",
                "opencode-go/deepseek-v4.1-flash",
                "working",
            )
            .await,
        );
    }
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "children", "{answer}");
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .contains("6 of 6 delegates are working"),
        "{answer}"
    );
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let (state, reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("queued", "children"));

    sqlx::query("update conversation_derived set activity_state='idle' where conversation_id=$1")
        .bind(working[0])
        .execute(&f.pool)
        .await
        .unwrap();
    make_due(&f.pool, queue_id).await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}

#[tokio::test]
async fn idle_waiting_and_paused_children_do_not_count_as_working() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    for state in [
        "idle",
        "waiting_for_user",
        "quota_paused",
        "stopped",
        "failed",
        "idle",
    ] {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            state,
        )
        .await;
    }
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
}

#[tokio::test]
async fn routed_spawn_obeys_the_working_children_limit() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    for _ in 0..6 {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/beam-free",
            "working",
        )
        .await;
    }
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "children", "{answer}");
}

#[tokio::test]
async fn stagger_queues_the_next_spawn_until_the_previous_child_is_old_enough() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, staggered()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let first_id: Uuid = serde_json::from_value(first["session_id"].clone()).unwrap();
    let first_start: DateTime<Utc> =
        sqlx::query_scalar("select created_at from conversations where id=$1")
            .bind(first_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();

    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "queued", "{second}");
    assert_eq!(second["reason"], "stagger", "{second}");
    let queue_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let (_state, _reason, _detail, _child, not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(
        not_before,
        first_start + chrono::TimeDelta::seconds(20),
        "{not_before} vs {first_start}"
    );
    let at: DateTime<Utc> = sqlx::query_scalar(
        "select run_at from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='spawn_dequeue'
            and payload->>'queue_id'=$2",
    )
    .bind(f.parent)
    .bind(queue_id.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        at, not_before,
        "the job must run at not_before, not the retry tick"
    );

    let outcome = f.run_dequeue(queue_id, not_before).await;
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}

#[tokio::test]
async fn a_burst_starts_in_fifo_order_one_stagger_apart() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, staggered()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let first_id: Uuid = serde_json::from_value(first["session_id"].clone()).unwrap();
    let first_start: DateTime<Utc> =
        sqlx::query_scalar("select created_at from conversations where id=$1")
            .bind(first_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let second = f.spawn_direct().await.unwrap();
    let third = f.spawn_direct().await.unwrap();
    assert_eq!(second["reason"], "stagger", "{second}");
    assert_eq!(third["reason"], "stagger", "{third}");
    let second_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let third_id: Uuid = serde_json::from_value(third["queue_id"].clone()).unwrap();
    assert!(second["position"].as_i64() < third["position"].as_i64());

    // The due tick starts the older item; the third waits for its own stagger.
    f.run_dequeue(third_id, first_start + chrono::TimeDelta::seconds(20))
        .await;
    let (second_state, _reason, _detail, second_child, _not_before) =
        queue_row(&f.pool, second_id).await;
    assert_eq!(second_state, "started");
    let second_start: DateTime<Utc> =
        sqlx::query_scalar("select created_at from conversations where id=$1")
            .bind(second_child.unwrap())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    // The next due tick sees the second child just started and pushes the third out.
    f.run_dequeue(third_id, first_start + chrono::TimeDelta::seconds(20))
        .await;
    let (third_state, third_reason, _detail, _child, third_not_before) =
        queue_row(&f.pool, third_id).await;
    assert_eq!(third_state, "queued");
    assert_eq!(third_reason, "stagger");
    assert_eq!(
        third_not_before,
        second_start + chrono::TimeDelta::seconds(20)
    );
    f.run_dequeue(third_id, second_start + chrono::TimeDelta::seconds(20))
        .await;
    let (third_state, _reason, _detail, third_child, _not_before) =
        queue_row(&f.pool, third_id).await;
    assert_eq!(third_state, "started", "{third_state}");
    assert!(third_child.is_some());
}

#[tokio::test]
async fn start_now_overrides_the_working_children_limit() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    for _ in 0..6 {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            "working",
        )
        .await;
    }
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["reason"], "children", "{answer}");
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

#[tokio::test]
async fn start_now_overrides_the_stagger() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, staggered()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["reason"], "stagger", "{second}");
    let queue_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

#[tokio::test]
async fn zero_working_children_disables_the_cap() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(
        pool,
        SessionToolsConfig {
            max_working_children: 0,
            spawn_stagger: std::time::Duration::ZERO,
            ..Default::default()
        },
    )
    .await;
    for _ in 0..6 {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            "working",
        )
        .await;
    }
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "started", "{second}");
}

#[tokio::test]
async fn zero_stagger_disables_the_pause() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "started", "{second}");
}

#[tokio::test]
async fn dequeue_rechecks_shared_pi_codex_conflict_and_spares_independent_api() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    catalog_account(
        &f.pool,
        f.machine,
        "codex",
        "codex",
        "work",
        json!([model("gpt-6.1", &["high"])]),
    )
    .await;
    catalog_account(
        &f.pool,
        f.machine,
        "pi",
        "pi",
        "work",
        json!([
            model("openai-codex/gpt-6.1", &["high"]),
            model("openai/gpt-6.1", &["high"])
        ]),
    )
    .await;
    sqlx::query("update owners set routing_policy=$2, spawn_whitelist=$3 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {
                "shared": {"title": "Общая", "candidates": [
                    {"harness": "pi", "model": "openai-codex/gpt-6.1", "effort": "high"}
                ]},
                "api": {"title": "API", "candidates": [
                    {"harness": "pi", "model": "openai/gpt-6.1", "effort": "high"}
                ]}
            },
            "providers": {"codex": {"max_weekly_percent": 80}},
            "max_parallel": {
                "pi/openai-codex/gpt-6.1": 1,
                "pi/openai/gpt-6.1": 1
            },
            "unknown_limits": "allow"
        }))
        .bind(json!([
            {"harness": "pi", "model": "openai-codex/gpt-6.1"},
            {"harness": "pi", "model": "openai/gpt-6.1"}
        ]))
        .execute(&f.pool)
        .await
        .unwrap();
    let busy_shared = child_of(&f.pool, f.parent, "pi", "openai-codex/gpt-6.1", "working").await;
    let busy_api = child_of(&f.pool, f.parent, "pi", "openai/gpt-6.1", "working").await;
    let queued_shared = f
        .call(
            "sessions.spawn",
            json!({"route": {"task_type": "shared"}, "brief": "общая"}),
        )
        .await
        .unwrap();
    assert_eq!(queued_shared["status"], "queued", "{queued_shared}");
    assert_eq!(queued_shared["reason"], "concurrency", "{queued_shared}");
    let shared_id: Uuid = serde_json::from_value(queued_shared["queue_id"].clone()).unwrap();
    let queued_api = f
        .call(
            "sessions.spawn",
            json!({"route": {"task_type": "api"}, "brief": "api"}),
        )
        .await
        .unwrap();
    assert_eq!(queued_api["status"], "queued", "{queued_api}");
    assert_eq!(queued_api["reason"], "concurrency", "{queued_api}");
    let api_id: Uuid = serde_json::from_value(queued_api["queue_id"].clone()).unwrap();

    // Общая пара Pi/Codex сменила метку: локальный источник codex@work больше
    // не совпадает с Pi@owner, а неделя codex@work ещё и красная.
    sqlx::query(
        "update machine_harnesses set account='owner' where machine_id=$1 and harness='pi'",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    let now = Utc::now();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                weekly_observed_at)
         values('codex','work',990,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=990,weekly_resets_at=$1,weekly_observed_at=$2",
    )
    .bind(now + chrono::TimeDelta::days(7))
    .bind(now - chrono::TimeDelta::minutes(1))
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update conversation_derived set activity_state='stopped'
          where conversation_id = any($1)",
    )
    .bind(vec![busy_shared, busy_api])
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update spawn_queue set not_before=now()-interval '1 second'
          where id = any($1)",
    )
    .bind(vec![shared_id, api_id])
    .execute(&f.pool)
    .await
    .unwrap();
    // Настоящий обработчик задания очереди: конфликт общей цели закрывает элемент
    // без перезапуска, независимый API-ключ openai/* стартует.
    f.run_dequeue(shared_id, Utc::now()).await;
    f.run_dequeue(shared_id, Utc::now()).await;
    let (shared_state, shared_result, shared_child, shared_attempts): (
        String,
        Option<Value>,
        Option<Uuid>,
        i32,
    ) = sqlx::query_as("select state,result,child_id,attempts from spawn_queue where id=$1")
        .bind(shared_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(shared_state, "failed", "{shared_result:?}");
    assert_eq!(
        shared_result.unwrap()["code"],
        "no_executor_available",
        "config conflict is terminal"
    );
    assert!(shared_child.is_none(), "no stale shared selection started");
    assert_eq!(shared_attempts, 0, "terminal failure is not rescheduled");
    let (api_state, api_child): (String, Option<Uuid>) =
        sqlx::query_as("select state,child_id from spawn_queue where id=$1")
            .bind(api_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(api_state, "started");
    let child = api_child.expect("independent API spawn started");
    let (harness, model): (String, String) =
        sqlx::query_as("select harness,model from conversations where id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(harness, "pi");
    assert_eq!(model, "openai/gpt-6.1");
    let still_queued: i64 = sqlx::query_scalar(
        "select count(*) from spawn_queue where parent_id=$1 and state='queued'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(still_queued, 0, "no retry loop remains");
}

/// Задание очереди ждёт пару до очереди родителя и после освобождения запускает
/// элемент ровно один раз.
#[tokio::test]
async fn queued_spawn_waits_for_pair_before_parent_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode','owner') on conflict do nothing",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='opencode' and account='owner' for update",
    )
    .fetch_one(&mut *holder)
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let pool2 = f.pool.clone();
    let context = f.context.clone();
    let owner = f.owner;
    let parent = f.parent;
    let task = tokio::spawn(async move {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: owner,
            conversation_id: Some(parent),
            run_at: Utc::now(),
            payload: json!({"action":"spawn_dequeue","queue_id":queue_id}),
            attempts: 0,
        };
        let runtime = spawn_queue::Runtime {
            registry: Some(&context.registry),
            session_tools: &context.config,
            spawn_queue: &context.spawn_queue,
            guards: &context.guards,
            routing_enabled: context.routing_enabled,
            routing_stale: context.routing_stale,
            routing_queue_horizon: context.routing_queue_horizon,
            limits: Some((*context.limits).clone()),
        };
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let mut tx = pool2.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            Utc::now(),
            Uuid::now_v7(),
            Some(&context.registry),
            &context.settle,
            &thresholds,
            Some(&runtime),
            None,
            &LimitsConfig::default(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    assert_free(
        &mut holder,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        f.parent,
    )
    .await;
    holder.commit().await.unwrap();
    let outcome = task.await.unwrap();
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
    let children: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(children, 1, "one child only");
}

/// Ручной запуск из очереди берёт пару до очереди родителя.
#[tokio::test]
async fn start_now_waits_for_pair_before_parent_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode','owner') on conflict do nothing",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='opencode' and account='owner' for update",
    )
    .fetch_one(&mut *holder)
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let pool2 = f.pool.clone();
    let context = f.context.clone();
    let owner = f.owner;
    let parent = f.parent;
    let task = tokio::spawn(async move {
        let runtime = spawn_queue::Runtime {
            registry: Some(&context.registry),
            session_tools: &context.config,
            spawn_queue: &context.spawn_queue,
            guards: &context.guards,
            routing_enabled: context.routing_enabled,
            routing_stale: context.routing_stale,
            routing_queue_horizon: context.routing_queue_horizon,
            limits: Some((*context.limits).clone()),
        };
        let mut tx = pool2.begin().await.unwrap();
        let result = spawn_queue::start_now_in_tx(
            &mut tx,
            &runtime,
            owner,
            parent,
            queue_id,
            Uuid::now_v7(),
            Utc::now(),
        )
        .await;
        tx.commit().await.unwrap();
        result
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    assert_free(
        &mut holder,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        f.parent,
    )
    .await;
    holder.commit().await.unwrap();
    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.status, "started");
    assert!(outcome.session_id.is_some());
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}

#[derive(sqlx::FromRow)]
struct PersistedQueueIntent {
    caller_intent: Option<Value>,
    resolved_kind: Option<String>,
    resolved_account: Option<String>,
    resolved_harness: Option<String>,
    route_task: Option<String>,
}

async fn named_work_counts(
    pool: &PgPool,
    parent: Uuid,
    owner: Uuid,
) -> (i64, i64, i64, i64, i64, i64) {
    let children: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(parent)
            .fetch_one(pool)
            .await
            .unwrap();
    let requests: i64 =
        sqlx::query_scalar("select count(*) from requests where conversation_id=$1")
            .bind(parent)
            .fetch_one(pool)
            .await
            .unwrap();
    let queue: i64 = sqlx::query_scalar("select count(*) from spawn_queue where parent_id=$1")
        .bind(parent)
        .fetch_one(pool)
        .await
        .unwrap();
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where owner_id=$1")
        .bind(owner)
        .fetch_one(pool)
        .await
        .unwrap();
    let commands: i64 = sqlx::query_scalar(
        "select count(*) from commands c join conversations v on v.id=c.conversation_id
          where v.owner_id=$1",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
    .unwrap();
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where owner_id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await
            .unwrap();
    (children, requests, queue, inputs, commands, assignments)
}

#[tokio::test]
async fn named_a_b_route_preview_spawn_stagger_wake_and_send_keep_exact_pair() {
    let pool = canterlot_hub::testkit::db().await;
    let (f, _connection, _restore) =
        named_go_fx(pool, staggered(), (100, 100, 100), (20, 20, 20)).await;
    set_go_policy(
        &f,
        "go_delivery",
        vec![
            go_candidate(
                "opencode",
                Some(GoIntentInput::explicit(GO_ACC_A)),
                None,
                &[],
            ),
            go_candidate("pi", Some(GoIntentInput::auto()), None, &[]),
        ],
    )
    .await;

    let preview = f
        .call("routing.preview", json!({"task_type":"go_delivery"}))
        .await
        .unwrap();
    assert_eq!(preview["decision"]["harness"], "pi", "{preview}");
    assert_eq!(preview["decision"]["model"], GO_MODEL, "{preview}");
    assert_eq!(preview["decision"]["go_account"], GO_ACC_B, "{preview}");
    assert_eq!(preview["decision"]["go_intent"], "auto", "{preview}");
    assert_eq!(preview["go"]["selected"]["account"], GO_ACC_B, "{preview}");
    let traces = preview["go"]["candidates"].as_array().expect("traces");
    let opencode = traces
        .iter()
        .find(|trace| trace["harness"] == "opencode")
        .expect("opencode trace");
    let account_a = opencode["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["account"] == GO_ACC_A)
        .expect("A trace");
    assert_eq!(account_a["outcome"], "refused", "{opencode}");
    assert!(
        account_a["refusal"]["code"].is_string(),
        "exhausted A must carry a refusal reason: {opencode}"
    );
    let pi = traces
        .iter()
        .find(|trace| trace["harness"] == "pi")
        .expect("pi trace");
    assert_eq!(pi["selected_account"], GO_ACC_B, "{pi}");
    let account_b = pi["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["account"] == GO_ACC_B)
        .expect("B trace");
    assert_eq!(account_b["outcome"], "selected", "{pi}");
    assert!(
        account_b["basis"]
            .as_str()
            .is_some_and(|basis| basis.starts_with("auto")),
        "{account_b}"
    );

    let args = json!({"route":{"task_type":"go_delivery"},"brief":"named immediate B"});
    let immediate_call = Uuid::now_v7();
    let spawned = session_tools::call(
        &f.context,
        &f.caller_with(immediate_call),
        "sessions.spawn",
        args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(spawned["status"], "started", "{spawned}");
    assert_eq!(spawned["go_account"], GO_ACC_B, "{spawned}");
    assert_eq!(spawned["go_confirmed"], false, "{spawned}");
    let child_b: Uuid = serde_json::from_value(spawned["session_id"].clone()).unwrap();
    assert_named_pair(&f.pool, child_b, "pi", GO_ACC_B).await;

    let queue_call = Uuid::now_v7();
    let queued = session_tools::call(
        &f.context,
        &f.caller_with(queue_call),
        "sessions.spawn",
        args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "stagger", "{queued}");
    assert_eq!(queued["go_account"], GO_ACC_B, "{queued}");
    assert_eq!(queued["go_confirmed"], false, "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    let (_state, reason, _detail, _child, not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(reason, "stagger");
    let persisted: PersistedQueueIntent = sqlx::query_as(
        "select spec #> '{args,go_intent}' caller_intent,
                spec #>> '{resolved_go,intent,kind}' resolved_kind,
                spec #>> '{resolved_go,choice,account}' resolved_account,
                spec #>> '{resolved_go,choice,harness}' resolved_harness,
                spec #>> '{args,route,task_type}' route_task
           from spawn_queue where id=$1",
    )
    .bind(queue_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(
        persisted.caller_intent.is_none(),
        "caller omitted top-level go_intent"
    );
    assert_eq!(persisted.resolved_kind.as_deref(), Some("auto"));
    assert_eq!(persisted.resolved_account.as_deref(), Some(GO_ACC_B));
    assert_eq!(persisted.resolved_harness.as_deref(), Some("pi"));
    assert_eq!(persisted.route_task.as_deref(), Some("go_delivery"));
    let persisted_job: (DateTime<Utc>, bool) = sqlx::query_as(
        "select run_at, payload->>'queue_id' = $2
           from scheduled_jobs
          where conversation_id=$1 and kind='session_task' and state='pending'
            and payload->>'action'='spawn_dequeue'",
    )
    .bind(f.parent)
    .bind(queue_id.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(persisted_job, (not_before, true));

    let mut conn = f.pool.acquire().await.unwrap();
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let item = views.iter().find(|item| item.id == queue_id).unwrap();
    assert_eq!(item.go_account.as_deref(), Some(GO_ACC_B));
    assert_eq!(item.task_type.as_deref(), Some("go_delivery"));
    assert_eq!(item.reason, "stagger");
    assert_eq!(item.state, "queued");
    drop(conn);

    let outcome = f.run_dequeue(queue_id, not_before).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let second_child = child.expect("second named child");
    assert_named_pair(&f.pool, second_child, "pi", GO_ACC_B).await;
    let children: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(children, 2, "immediate + dequeued child only");

    let send_call = Uuid::now_v7();
    let sent = session_tools::call(
        &f.context,
        &f.caller_with(send_call),
        "sessions.send",
        json!({"session_id": second_child, "text": "continue named B"}),
    )
    .await
    .unwrap();
    assert_eq!(sent["go_account"], GO_ACC_B, "{sent}");
    assert_eq!(sent["go_confirmed"], false, "{sent}");
    let continuation: (String, String, String, Option<Uuid>, String, String) = sqlx::query_as(
        "select p.origin, p.actor, p.intent, p.approval_id, b.harness, b.account
           from go_command_policies p
           join go_command_bindings b on b.command_id=p.command_id
          where p.conversation_id=$1 and b.kind='go_input'
            and p.origin='tool'
          order by p.created_at desc limit 1",
    )
    .bind(second_child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        (
            continuation.0.as_str(),
            continuation.1.as_str(),
            continuation.2.as_str(),
            continuation.3,
            continuation.4.as_str(),
            continuation.5.as_str(),
        ),
        ("tool", "delegate", "auto", None, "pi", GO_ACC_B)
    );
}

#[tokio::test]
async fn named_send_waits_for_owner_before_conversation_locks() {
    let pool = testkit::db().await;
    let (f, _connection, _restore) =
        named_go_fx(pool, staggered(), (20, 20, 20), (20, 20, 20)).await;
    set_go_policy(
        &f,
        "go_send_fence",
        vec![go_candidate(
            "opencode",
            Some(GoIntentInput::explicit(GO_ACC_A)),
            None,
            &[],
        )],
    )
    .await;
    let started = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"go_send_fence"},"brief":"named target"}),
        )
        .await
        .unwrap();
    assert_eq!(started["status"], "started", "{started}");
    let target: Uuid = serde_json::from_value(started["session_id"].clone()).unwrap();
    assert_named_pair(&f.pool, target, "opencode", GO_ACC_A).await;

    let mut holder = canterlot_hub::db::begin(&f.pool).await.unwrap();
    let holder_pid = pid(&mut holder).await;
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('canterlot:attributes:'||$1::text,0))",
    )
    .bind(f.owner)
    .execute(&mut *holder)
    .await
    .unwrap();

    let caller = f.caller();
    let args = json!({"session_id":target,"text":"continue named target"});
    let send = session_tools::call(&f.context, &caller, "sessions.send", args.clone());
    let observe_and_probe = async {
        // У держателя только замок владельца. Проверяем строки лишь после того,
        // как PostgreSQL подтвердил, что отправка ждёт именно его.
        let mut waiting = false;
        for _ in 0..200_000 {
            waiting = sqlx::query_scalar(
                "select exists(select 1 from pg_locks
                 where locktype='advisory' and not granted and $1=any(pg_blocking_pids(pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
            if waiting {
                break;
            }
        }
        assert!(waiting, "named send never waited for the owner fence");

        let mut probes = Vec::new();
        for conversation in [f.parent, target] {
            sqlx::query("savepoint conversation_probe")
                .execute(&mut *holder)
                .await
                .unwrap();
            let probe = sqlx::query_scalar::<_, Uuid>(
                "select id from conversations where id=$1 for update nowait",
            )
            .bind(conversation)
            .fetch_one(&mut *holder)
            .await;
            sqlx::query("rollback to savepoint conversation_probe")
                .execute(&mut *holder)
                .await
                .unwrap();
            sqlx::query("release savepoint conversation_probe")
                .execute(&mut *holder)
                .await
                .unwrap();
            probes.push(probe);
        }
        holder.rollback().await.unwrap();
        probes
    };
    let (sent, probes) = tokio::join!(send, observe_and_probe);
    let sent = sent.unwrap();
    assert_eq!(sent["go_account"], GO_ACC_A, "{sent}");
    assert_eq!(sent["deduplicated"], false, "{sent}");
    let replay = session_tools::call(&f.context, &caller, "sessions.send", args)
        .await
        .unwrap();
    assert_eq!(replay, sent);
    let target_count: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and idempotency_key=$2",
    )
    .bind(target)
    .bind(format!("agent:{}", caller.call_id))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(target_count, 1);

    sqlx::query("update conversations set archived_at=now() where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    let archived = f
        .call("sessions.send", json!({"session_id":target,"text":"new"}))
        .await
        .unwrap_err();
    assert_eq!(archived.code, Code::ConversationClosed);

    assert!(
        probes.iter().all(Result::is_ok),
        "owner-first FOR UPDATE NOWAIT failed on caller or target: {probes:?}"
    );

    let (deps, _dir) =
        testkit::test_app_deps(f.pool.clone(), testkit::test_http_config(), None).await;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let path = format!("/api/v1/conversations/{target}");
    let refused = client
        .send(Method::DELETE, &path, Some("named-live"), None)
        .await;
    assert_eq!(refused.status, 409, "{:?}", refused.body);
    assert_eq!(
        refused.json::<Value>()["error"]["code"],
        "conversation_live"
    );
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 and state not in ('stopped','failed')",
    )
    .bind(target)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    canterlot_hub::executions::set_state(
        &f.pool,
        execution,
        canterlot_hub::model::ExecutionState::Failed,
        Some("start_rejected"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();

    let mut queue = canterlot_hub::db::begin(&f.pool).await.unwrap();
    let queue_pid = pid(&mut queue).await;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(target)
        .execute(&mut *queue)
        .await
        .unwrap();
    let trash = client.send(Method::DELETE, &path, Some("named-stopped"), None);
    let send_after_trash = async {
        // Корзина держит владельца и ждёт очередь. Отправка должна встать за ней.
        waiting_behind(&f.pool, queue_pid, 1).await;
        f.call(
            "sessions.send",
            json!({"session_id":target,"text":"racing trash"}),
        )
        .await
    };
    let release_queue = async {
        waiting_behind(&f.pool, queue_pid, 2).await;
        queue.commit().await.unwrap();
    };
    let (trashed, refused, ()) = tokio::join!(trash, send_after_trash, release_queue);
    assert_eq!(trashed.status, 204, "{:?}", trashed.body);
    assert_eq!(refused.unwrap_err().code, Code::SessionNotFound);
    let purged = client
        .send(
            Method::DELETE,
            &format!("{path}/trash"),
            Some("named-purge"),
            None,
        )
        .await;
    assert_eq!(purged.status, 204, "{:?}", purged.body);
    let removed = f
        .call(
            "sessions.send",
            json!({"session_id":target,"text":"after purge"}),
        )
        .await
        .unwrap_err();
    assert_eq!(removed.code, Code::SessionNotFound);
}

#[tokio::test]
async fn named_replay_keeps_absent_caller_intent_and_rejects_changed_request() {
    let pool = canterlot_hub::testkit::db().await;
    let (f, _connection, _restore) =
        named_go_fx(pool, staggered(), (100, 100, 100), (20, 20, 20)).await;
    set_go_policy(
        &f,
        "go_replay",
        vec![
            go_candidate(
                "opencode",
                Some(GoIntentInput::explicit(GO_ACC_A)),
                None,
                &[],
            ),
            go_candidate("pi", Some(GoIntentInput::auto()), None, &[]),
        ],
    )
    .await;
    let router_args = json!({"route":{"task_type":"go_replay"},"brief":"replay immediate"});
    let immediate_call = Uuid::now_v7();
    let spawned = session_tools::call(
        &f.context,
        &f.caller_with(immediate_call),
        "sessions.spawn",
        router_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(spawned["status"], "started", "{spawned}");
    assert_eq!(spawned["go_account"], GO_ACC_B, "{spawned}");
    let child: Uuid = serde_json::from_value(spawned["session_id"].clone()).unwrap();

    // Смена политики не должна заставлять повтор того же вызова выбирать заново.
    set_go_policy(
        &f,
        "go_replay",
        vec![go_candidate(
            "pi",
            Some(GoIntentInput::explicit(GO_ACC_A)),
            None,
            &[],
        )],
    )
    .await;
    let retry = session_tools::call(
        &f.context,
        &f.caller_with(immediate_call),
        "sessions.spawn",
        router_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(retry["status"], "started", "{retry}");
    assert_eq!(retry["session_id"], json!(child), "{retry}");
    assert_eq!(retry["go_account"], GO_ACC_B, "{retry}");
    let children: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(children, 1);
    let changed = session_tools::call(
        &f.context,
        &f.caller_with(immediate_call),
        "sessions.spawn",
        json!({"route":{"task_type":"go_replay"},"brief":"replay immediate",
               "go_intent":{"kind":"auto"}}),
    )
    .await
    .unwrap_err();
    assert_eq!(changed.code, Code::InvalidArguments, "{}", changed.message);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from conversations where parent_conversation_id=$1"
        )
        .bind(f.parent)
        .fetch_one(&f.pool)
        .await
        .unwrap(),
        1
    );
    // Прежняя строка без сохранённого исходного поля всё ещё повторяется без
    // ложного конфликта; явно другое намерение против цели остаётся отказом.
    sqlx::query("update conversations set spawn_caller_go_intent=null where id=$1")
        .bind(child)
        .execute(&f.pool)
        .await
        .unwrap();
    let old_retry = session_tools::call(
        &f.context,
        &f.caller_with(immediate_call),
        "sessions.spawn",
        router_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(old_retry["session_id"], json!(child), "{old_retry}");
    let old_changed = session_tools::call(
        &f.context,
        &f.caller_with(immediate_call),
        "sessions.spawn",
        json!({"route":{"task_type":"go_replay"},"brief":"replay immediate",
               "go_intent":{"kind":"explicit","account":GO_ACC_A}}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        old_changed.code,
        Code::InvalidArguments,
        "{}",
        old_changed.message
    );

    set_go_policy(
        &f,
        "go_replay",
        vec![
            go_candidate(
                "opencode",
                Some(GoIntentInput::explicit(GO_ACC_A)),
                None,
                &[],
            ),
            go_candidate("pi", Some(GoIntentInput::auto()), None, &[]),
        ],
    )
    .await;
    let queue_call = Uuid::now_v7();
    let queued = session_tools::call(
        &f.context,
        &f.caller_with(queue_call),
        "sessions.spawn",
        router_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "stagger", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    set_go_policy(
        &f,
        "go_replay",
        vec![go_candidate(
            "opencode",
            Some(GoIntentInput::explicit(GO_ACC_A)),
            None,
            &[],
        )],
    )
    .await;
    let retry = session_tools::call(
        &f.context,
        &f.caller_with(queue_call),
        "sessions.spawn",
        router_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(retry["status"], "queued", "{retry}");
    assert_eq!(retry["queue_id"], json!(queue_id), "{retry}");
    let changed = session_tools::call(
        &f.context,
        &f.caller_with(queue_call),
        "sessions.spawn",
        json!({"route":{"task_type":"go_replay"},"brief":"replay immediate",
               "go_intent":{"kind":"explicit","account":GO_ACC_A}}),
    )
    .await
    .unwrap_err();
    assert_eq!(changed.code, Code::InvalidArguments, "{}", changed.message);
    let queue_rows: i64 = sqlx::query_scalar("select count(*) from spawn_queue where parent_id=$1")
        .bind(f.parent)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(queue_rows, 1);

    // Карточка с явным кандидатом без верхнего go_intent: повтор после смены
    // политики возвращает ту же заявку, а изменённый запрос отклоняется.
    set_go_permissions(&f.pool, f.owner, GO_ACC_A, false, false).await;
    set_go_permissions(&f.pool, f.owner, GO_ACC_B, false, false).await;
    set_go_policy(
        &f,
        "go_approval_replay",
        vec![go_candidate(
            "opencode",
            Some(GoIntentInput::explicit(GO_ACC_B)),
            None,
            &[],
        )],
    )
    .await;
    let pending_call = Uuid::now_v7();
    let pending_args = json!({"route":{"task_type":"go_approval_replay"},"brief":"pending replay"});
    let pending = session_tools::call(
        &f.context,
        &f.caller_with(pending_call),
        "sessions.spawn",
        pending_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(pending["status"], "pending_approval", "{pending}");
    let request: Uuid = serde_json::from_value(pending["request_id"].clone()).unwrap();
    set_go_policy(
        &f,
        "go_approval_replay",
        vec![go_candidate(
            "pi",
            Some(GoIntentInput::explicit(GO_ACC_B)),
            None,
            &[],
        )],
    )
    .await;
    let retry = session_tools::call(
        &f.context,
        &f.caller_with(pending_call),
        "sessions.spawn",
        pending_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(retry["status"], "pending_approval", "{retry}");
    assert_eq!(retry["request_id"], json!(request), "{retry}");
    let changed = session_tools::call(
        &f.context,
        &f.caller_with(pending_call),
        "sessions.spawn",
        json!({"route":{"task_type":"go_approval_replay"},"brief":"pending replay",
               "go_intent":{"kind":"explicit","account":GO_ACC_A}}),
    )
    .await
    .unwrap_err();
    assert_eq!(changed.code, Code::InvalidArguments, "{}", changed.message);
    // Старая запись без нового поля всё ещё повторяется при прежнем запросе.
    sqlx::query(
        "update requests
            set request_payload = request_payload
                  - 'caller_go_intent_recorded' - 'caller_go_intent'
          where id=$1",
    )
    .bind(request)
    .execute(&f.pool)
    .await
    .unwrap();
    let old_pending = session_tools::call(
        &f.context,
        &f.caller_with(pending_call),
        "sessions.spawn",
        pending_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(old_pending["request_id"], json!(request), "{old_pending}");
    let requests: i64 =
        sqlx::query_scalar("select count(*) from requests where conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(requests, 1, "no duplicate card on replay");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from conversations where parent_conversation_id=$1"
        )
        .bind(f.parent)
        .fetch_one(&f.pool)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn named_queue_http_start_now_revocation_and_attachments_stay_bounded() {
    let pool = canterlot_hub::testkit::db().await;
    let (f, _connection, _restore) =
        named_go_fx(pool, staggered(), (100, 100, 100), (20, 20, 20)).await;
    set_go_policy(
        &f,
        "go_queue",
        vec![
            go_candidate(
                "opencode",
                Some(GoIntentInput::explicit(GO_ACC_A)),
                None,
                &[],
            ),
            go_candidate("pi", Some(GoIntentInput::auto()), None, &[]),
        ],
    )
    .await;
    let route_args = json!({"route":{"task_type":"go_queue"},"brief":"named queue"});
    let base_call = Uuid::now_v7();
    let base = session_tools::call(
        &f.context,
        &f.caller_with(base_call),
        "sessions.spawn",
        route_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(base["status"], "started", "{base}");
    let base_child: Uuid = serde_json::from_value(base["session_id"].clone()).unwrap();

    let start_call = Uuid::now_v7();
    let queued = session_tools::call(
        &f.context,
        &f.caller_with(start_call),
        "sessions.spawn",
        route_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "stagger", "{queued}");
    assert_eq!(queued["go_account"], GO_ACC_B, "{queued}");
    let start_queue: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();

    let (mut deps, _dir) =
        testkit::test_app_deps(f.pool.clone(), testkit::test_http_config(), None).await;
    assert_eq!(deps.installation.owner_id, f.owner);
    deps.registry = f.context.registry.clone();
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let listed = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/spawn-queue", f.parent),
            None,
            None,
        )
        .await;
    assert_eq!(listed.status, 200, "{:?}", listed.body);
    let listed = listed.json::<Value>();
    let item = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == start_queue.to_string())
        .expect("queued named item");
    assert_eq!(item["go_account"], GO_ACC_B, "{item}");
    assert_eq!(item["task_type"], "go_queue", "{item}");
    assert_eq!(item["reason"], "stagger", "{item}");

    let started = client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{}/spawn-queue/{}/start-now",
                f.parent, start_queue
            ),
            Some("named-start-now"),
            None,
        )
        .await;
    assert_eq!(started.status, 200, "{:?}", started.body);
    let started = started.json::<Value>();
    assert_eq!(started["status"], "started", "{started}");
    assert_eq!(started["go_account"], GO_ACC_B, "{started}");
    let started_child: Uuid = serde_json::from_value(started["session_id"].clone()).unwrap();
    assert_named_pair(&f.pool, started_child, "pi", GO_ACC_B).await;
    assert_ne!(started_child, base_child);

    let revoke_call = Uuid::now_v7();
    let queued = session_tools::call(
        &f.context,
        &f.caller_with(revoke_call),
        "sessions.spawn",
        route_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "stagger", "{queued}");
    let revoke_queue: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    let before_revoke = named_work_counts(&f.pool, f.parent, f.owner).await;
    set_go_permissions(&f.pool, f.owner, GO_ACC_B, false, false).await;
    let outcome = f
        .run_dequeue(revoke_queue, Utc::now() + TimeDelta::seconds(60))
        .await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, detail, child, _not_before) = queue_row(&f.pool, revoke_queue).await;
    assert_eq!(state, "failed", "{detail}");
    assert!(child.is_none(), "permission revocation must not substitute");
    let after_revoke = named_work_counts(&f.pool, f.parent, f.owner).await;
    assert_eq!(
        after_revoke.0, before_revoke.0,
        "revoked queue item must not create a child"
    );
    assert_eq!(
        after_revoke.5, before_revoke.5,
        "revoked queue item must not register a turn"
    );

    let before_attach = named_work_counts(&f.pool, f.parent, f.owner).await;
    let refused_spawn = session_tools::call(
        &f.context,
        &f.caller_with(Uuid::now_v7()),
        "sessions.spawn",
        json!({"route":{"task_type":"go_queue"},"brief":"attachment must fail early",
               "attachment_ids":[Uuid::now_v7()]}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused_spawn.code, Code::AttachmentNotAvailable);
    let after_spawn_attach = named_work_counts(&f.pool, f.parent, f.owner).await;
    assert_eq!(after_spawn_attach, before_attach);
    let refused_send = session_tools::call(
        &f.context,
        &f.caller_with(Uuid::now_v7()),
        "sessions.send",
        json!({"session_id": started_child, "text":"attachment must fail early",
               "attachment_ids":[Uuid::now_v7()]}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused_send.code, Code::AttachmentNotAvailable);
    let after_send_attach = named_work_counts(&f.pool, f.parent, f.owner).await;
    assert_eq!(after_send_attach, before_attach);
}

#[tokio::test]
async fn named_one_time_approval_job_consumes_and_send_does_not_transfer_it() {
    let pool = canterlot_hub::testkit::db().await;
    let (f, _connection, _restore) =
        named_go_fx(pool, staggered(), (20, 20, 20), (20, 20, 20)).await;
    set_go_permissions(&f.pool, f.owner, GO_ACC_A, false, false).await;
    set_go_policy(
        &f,
        "go_approval",
        vec![go_candidate(
            "opencode",
            Some(GoIntentInput::explicit(GO_ACC_A)),
            None,
            &[],
        )],
    )
    .await;
    let approval_call = Uuid::now_v7();
    let args = json!({"route":{"task_type":"go_approval"},"brief":"one-time approval"});
    let pending = session_tools::call(
        &f.context,
        &f.caller_with(approval_call),
        "sessions.spawn",
        args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(pending["status"], "pending_approval", "{pending}");
    assert_eq!(pending["go_account"], GO_ACC_A, "{pending}");
    assert_eq!(pending["go_confirmed"], false, "{pending}");
    let request: Uuid = serde_json::from_value(pending["request_id"].clone()).unwrap();
    let (kind, state, account, intent_kind, caller_intent): (
        String,
        String,
        String,
        String,
        Option<Value>,
    ) = sqlx::query_as(
        "select kind,state,request_payload #>> '{go,choice,account}',
                request_payload #>> '{go,intent,kind}',
                request_payload #> '{caller_go_intent}'
           from requests where id=$1",
    )
    .bind(request)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(kind, "spawn_approval");
    assert_eq!(state, "open");
    assert_eq!(account, GO_ACC_A);
    assert_eq!(intent_kind, "explicit");
    assert!(caller_intent.is_none());
    let approval: (String, String, String) = sqlx::query_as(
        "select state,account,model from go_explicit_approvals
          where owner_id=$1 and operation_key=$2",
    )
    .bind(f.owner)
    .bind(format!("spawn:{request}"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        approval,
        ("pending".into(), GO_ACC_A.into(), GO_MODEL.into())
    );
    let decided = owner_decides(&f.pool, f.owner, f.parent, request, "named-approval").await;
    assert!(
        matches!(decided, Ok(DecisionResult::Committed { .. })),
        "{decided:?}"
    );
    let outcome = f
        .run_job(json!({"action":"spawn","request_id":request}))
        .await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let child: Uuid = sqlx::query_scalar(
        "select id from conversations where parent_conversation_id=$1 order by created_at desc limit 1",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_named_pair(&f.pool, child, "opencode", GO_ACC_A).await;
    let consumed: (String, Option<Uuid>, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "select state,consumed_conversation_id,consumed_turn_id,consumed_start_command_id
           from go_explicit_approvals where owner_id=$1 and operation_key=$2",
    )
    .bind(f.owner)
    .bind(format!("spawn:{request}"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(consumed.0, "consumed");
    assert_eq!(consumed.1, Some(child));
    assert!(consumed.2.is_some());
    assert!(consumed.3.is_some());
    let close_payload: Value = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='spawn_close'
            and payload->>'request_id'=$2
          order by id desc limit 1",
    )
    .bind(f.parent)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let close = f.run_job(close_payload).await;
    assert!(matches!(close, JobOutcome::Done(_)), "{close:?}");
    let request_state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(request_state, "decision_applied");

    let policies_before: i64 =
        sqlx::query_scalar("select count(*) from go_command_policies where conversation_id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let rejected_call = Uuid::now_v7();
    let rejected = session_tools::call(
        &f.context,
        &f.caller_with(rejected_call),
        "sessions.send",
        json!({"session_id": child, "text":"continuation without new right"}),
    )
    .await
    .unwrap_err();
    assert_ne!(rejected.code, Code::Internal, "{rejected:?}");
    let policies_after: i64 =
        sqlx::query_scalar("select count(*) from go_command_policies where conversation_id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        policies_after, policies_before,
        "one-time start approval must not authorize continuation"
    );
    let tool_origin: i64 = sqlx::query_scalar(
        "select count(*) from go_command_policies
          where conversation_id=$1 and origin='tool'",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(tool_origin, 0);
    set_go_permissions(&f.pool, f.owner, GO_ACC_A, true, true).await;
    let sent = session_tools::call(
        &f.context,
        &f.caller_with(Uuid::now_v7()),
        "sessions.send",
        json!({"session_id": child, "text":"continuation with current right"}),
    )
    .await
    .unwrap();
    assert_eq!(sent["go_account"], GO_ACC_A, "{sent}");
    assert_eq!(sent["go_confirmed"], false, "{sent}");
    let origin: (String, String, String, Option<Uuid>, String, String) = sqlx::query_as(
        "select p.origin,p.actor,p.intent,p.approval_id,b.harness,b.account
           from go_command_policies p
           join go_command_bindings b on b.command_id=p.command_id
          where p.conversation_id=$1 and b.kind='go_input' and p.origin='tool'
          order by p.created_at desc limit 1",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        (
            origin.0.as_str(),
            origin.1.as_str(),
            origin.2.as_str(),
            origin.3,
            origin.4.as_str(),
            origin.5.as_str(),
        ),
        ("tool", "delegate", "explicit", None, "opencode", GO_ACC_A)
    );
}

#[tokio::test]
async fn named_same_model_candidates_pin_selected_identity_without_substitution() {
    let pool = canterlot_hub::testkit::db().await;
    let (f, _connection, _restore) =
        named_go_fx(pool, staggered(), (100, 100, 100), (20, 20, 20)).await;
    let custom_preset = Uuid::now_v7();
    sqlx::query(
        "insert into instruction_presets(id,owner_id,title,revision,origin)
         values($1,$2,'Named route custom',1,'owner')",
    )
    .bind(custom_preset)
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into instruction_preset_revisions(preset_id,revision,text,edited_by)
         values($1,1,'Named route profile','owner')",
    )
    .bind(custom_preset)
    .execute(&f.pool)
    .await
    .unwrap();
    let custom_preset = custom_preset.to_string();
    let selected_candidates = vec![
        go_candidate(
            "opencode",
            Some(GoIntentInput::explicit(GO_ACC_A)),
            Some("clean"),
            &["/tmp/w"],
        ),
        go_candidate(
            "opencode",
            Some(GoIntentInput::auto()),
            Some(&custom_preset),
            &[],
        ),
    ];
    set_go_policy(&f, "go_duplicate", selected_candidates).await;
    let preview = f
        .call("routing.preview", json!({"task_type":"go_duplicate"}))
        .await
        .unwrap();
    assert_eq!(preview["decision"]["harness"], "opencode", "{preview}");
    assert_eq!(preview["decision"]["go_account"], GO_ACC_B, "{preview}");
    assert_eq!(
        preview["decision"]["preset"].as_str(),
        Some(custom_preset.as_str()),
        "{preview}"
    );
    let traces = preview["go"]["candidates"].as_array().unwrap();
    let first = traces
        .iter()
        .find(|trace| trace["accounts"][0]["account"] == GO_ACC_A)
        .unwrap();
    assert_eq!(first["verdict"], "excluded_workdir", "{first}");
    let second = traces
        .iter()
        .find(|trace| trace["verdict"] == "chosen")
        .unwrap();
    assert_eq!(second["selected_account"], GO_ACC_B, "{second}");

    let route_args = json!({"route":{"task_type":"go_duplicate"},"brief":"duplicate named"});
    let first_call = Uuid::now_v7();
    let first = session_tools::call(
        &f.context,
        &f.caller_with(first_call),
        "sessions.spawn",
        route_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "started", "{first}");
    assert_eq!(first["go_account"], GO_ACC_B, "{first}");
    let first_child: Uuid = serde_json::from_value(first["session_id"].clone()).unwrap();
    assert_named_pair(&f.pool, first_child, "opencode", GO_ACC_B).await;
    let profile: String =
        sqlx::query_scalar("select instruction_profile from conversations where id=$1")
            .bind(first_child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(profile, custom_preset);

    let second_call = Uuid::now_v7();
    let queued = session_tools::call(
        &f.context,
        &f.caller_with(second_call),
        "sessions.spawn",
        route_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "stagger", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    let (pin_preset, pin_intent, pin_excluded): (Option<String>, Option<String>, Value) =
        sqlx::query_as(
            "select spec #>> '{resolved_go,route,candidate,preset}',
                    spec #>> '{resolved_go,route,candidate,go_intent,kind}',
                    coalesce(spec #> '{resolved_go,route,candidate,exclude_workdirs}',
                             '[]'::jsonb)
               from spawn_queue where id=$1",
        )
        .bind(queue_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(pin_preset.as_deref(), Some(custom_preset.as_str()));
    assert_eq!(pin_intent.as_deref(), Some("auto"));
    assert_eq!(pin_excluded, json!([]));
    let (_state, _reason, _detail, _child, not_before) = queue_row(&f.pool, queue_id).await;
    let outcome = f.run_dequeue(queue_id, not_before).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let second_child = child.expect("dequeued duplicate candidate child");
    assert_named_pair(&f.pool, second_child, "opencode", GO_ACC_B).await;
    let profile: String =
        sqlx::query_scalar("select instruction_profile from conversations where id=$1")
            .bind(second_child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(profile, custom_preset);

    let third_call = Uuid::now_v7();
    let queued = session_tools::call(
        &f.context,
        &f.caller_with(third_call),
        "sessions.spawn",
        route_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    let third_queue: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    // Удаляем именно выбранного второго кандидата, оставляя другой кандидат той же
    // модели: выдача должна отказать, а не подставить сохранённый первым.
    set_go_policy(
        &f,
        "go_duplicate",
        vec![go_candidate(
            "opencode",
            Some(GoIntentInput::explicit(GO_ACC_A)),
            Some("clean"),
            &["/tmp/w"],
        )],
    )
    .await;
    let children_before: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let outcome = f
        .run_dequeue(third_queue, Utc::now() + TimeDelta::seconds(60))
        .await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, third_queue).await;
    assert_eq!(state, "failed");
    assert!(
        child.is_none(),
        "removed selected candidate must not be replaced"
    );
    let children_after: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(children_after, children_before);
}

#[tokio::test]
async fn typed_policy_change_keeps_absent_legacy_schedule_off_named_path() {
    let pool = canterlot_hub::testkit::db().await;
    let (f, _connection, _restore) =
        named_go_fx(pool, no_stagger(), (20, 20, 20), (20, 20, 20)).await;
    set_go_policy(
        &f,
        "legacy_typed",
        vec![go_candidate("opencode", None, None, &[])],
    )
    .await;
    let now = Utc::now();
    let schedule = schedules::create(
        &f.pool,
        f.owner,
        &format!("legacy-typed-{}", Uuid::now_v7()),
        NewSchedule {
            name: "Legacy route schedule".into(),
            cron: "0 9 * * *".into(),
            timezone: Some("UTC".into()),
            target: ScheduleTarget::NewSession {
                machine_id: f.machine,
                workdir: "/tmp/w".into(),
                route: Some(RouteTarget {
                    task_type: "legacy_typed".into(),
                    level: None,
                }),
                executor: None,
                preset: None,
                permission_mode: Some("bypass".into()),
                group_id: None,
            },
            prompt: "legacy route prompt".into(),
            native_auto_revision: None,
            go_intent: None,
            precheck: None,
            precheck_timeout_seconds: None,
            catch_up_minutes: Some(60),
            overlap: Some(OverlapPolicy::Allow),
            title_template: None,
        },
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    // После создания расписания владельческая политика получает типизированное
    // намерение у кандидата; пустое намерение расписания не должно стать Авто.
    set_go_policy(
        &f,
        "legacy_typed",
        vec![go_candidate(
            "opencode",
            Some(GoIntentInput::explicit(GO_ACC_A)),
            None,
            &[],
        )],
    )
    .await;
    sqlx::query("update schedules set next_fire_at=$2 where id=$1")
        .bind(schedule.id)
        .bind(now - TimeDelta::seconds(30))
        .execute(&f.pool)
        .await
        .unwrap();
    let subscribed = f.context.registry.clone();
    let scheduler = Scheduler::new(
        f.pool.clone(),
        Dispatcher::channel().0,
        SchedulerConfig::default(),
    )
    .with_limits(subscribed.clone(), LimitsConfig::default())
    .with_named_authority(Arc::new(PolicyNamedAuthority::new(PriceBook::default())))
    .with_session_tools((*f.context.config).clone())
    .with_orchestrator(&Default::default());
    let mut tx = canterlot_hub::db::begin(&f.pool).await.unwrap();
    let claimed = schedules::claim_due(&mut tx, now, 32).await.unwrap();
    tx.commit().await.unwrap();
    let run = claimed
        .into_iter()
        .find(|claimed| claimed.run.schedule_id == schedule.id)
        .expect("due legacy schedule");
    schedules::admission::admit(&scheduler, run).await;
    let (state, session_id): (String, Option<Uuid>) = sqlx::query_as(
        "select state,session_id from schedule_runs where schedule_id=$1
          order by created_at desc limit 1",
    )
    .bind(schedule.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(state, "started");
    let session = session_id.expect("legacy schedule session");
    let named_bindings: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where conversation_id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        named_bindings, 0,
        "absent schedule must stay on legacy path"
    );
    let named_commands: i64 =
        sqlx::query_scalar("select count(*) from go_command_bindings where conversation_id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(named_commands, 0, "legacy schedule must not issue go_start");
}
