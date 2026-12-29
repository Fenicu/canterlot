use super::*;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use canterlot_proto::go_declarations::SCHEMA_VERSION;
use canterlot_proto::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoSourceDeclaration, GoSourceState,
    GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollSuccess,
    GoUsagePollWindow, GoUsageWindowStatus,
};
use chrono::Duration as ChronoDuration;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::config::{HubTimers, LimitsConfig, PriceConfig};
use crate::delivery::ContentBlock;
use crate::delivery::dispatch::BlockReason;
use crate::delivery::submit::SubmitInput;
use crate::go_declarations::{self, DeclarationOutcome};
use crate::go_named::{GoPricing, NamedValidationContext};
use crate::go_policy::{
    self, ExplicitApprovalRequest, ExplicitApprovalUse, GoPolicyError, NamedPolicyOrigin,
    PolicyNamedAuthority,
};
use crate::go_usage::{
    self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
    RecordedPollReply,
};
use crate::model::ExecutionState;
use crate::outbox;
use crate::pricing::PriceBook;
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::GO_SUBSCRIPTION;
use crate::session::Registry;
use crate::session_tools::go_selection::{
    AccountIntent, Actor, HardAccessBlock, Refusal, SelectionBasis,
};
use crate::session_tools::routing::{
    self, Candidate, Policy, ProviderThresholds, RouteError, RouteRequest, TaskType,
};
use crate::testkit::{self, Seed};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const TASK: &str = "go_account_task";
const CONNECTION: Uuid = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_0001);
const CONNECTION_B: Uuid = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_0002);
const RESTORE: Uuid = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_0003);
const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/test-free-model";
const MODEL_UNPRICED_FREE: &str = "opencode-go/unknown-free";
const ACC_A: &str = "go-a";
const ACC_B: &str = "go-b";
const STALE: Duration = Duration::from_secs(300);

fn at(seconds: i64) -> DateTime<Utc> {
    Utc::now() - ChronoDuration::seconds(60) + ChronoDuration::seconds(seconds)
}

fn profile_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_1011),
        ACC_B => Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_1012),
        other => panic!("unknown synthetic account {other}"),
    }
}

fn revision_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_2011),
        ACC_B => Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_2012),
        other => panic!("unknown synthetic account {other}"),
    }
}

fn price_book() -> PriceBook {
    let mut overrides = BTreeMap::new();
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

fn ctx_with_book(book: PriceBook, stale: Duration) -> NamedValidationContext {
    NamedValidationContext::with_authority(
        CONNECTION,
        RESTORE,
        stale,
        Arc::new(PolicyNamedAuthority::new(book)),
    )
}

fn ctx() -> NamedValidationContext {
    ctx_with_book(price_book(), STALE)
}

fn ctx_on(connection: Uuid, book: PriceBook, stale: Duration) -> NamedValidationContext {
    NamedValidationContext::with_authority(
        connection,
        RESTORE,
        stale,
        Arc::new(PolicyNamedAuthority::new(book)),
    )
}

fn text(value: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text {
        text: value.to_owned(),
    }]
}

fn gate() -> crate::delivery::dispatch::GateInputs {
    crate::delivery::dispatch::GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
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

fn policy_with_threshold(candidates: Vec<Candidate>, threshold: f64) -> Policy {
    Policy {
        task_types: BTreeMap::from([(
            TASK.to_owned(),
            TaskType {
                title: "Synthetic Go task".into(),
                candidates,
                preset: None,
                isolated: Some(false),
                expected_minutes: 60,
            },
        )]),
        providers: BTreeMap::from([(
            "opencode".to_owned(),
            ProviderThresholds {
                max_weekly_percent: Some(threshold),
                max_five_hour_percent: Some(threshold),
                max_monthly_percent: Some(threshold),
                max_weekly_fable_percent: None,
            },
        )]),
        unlimited_models: Vec::new(),
        max_parallel: BTreeMap::new(),
        unknown_limits: routing::UnknownLimits::Allow,
    }
}

fn policy(candidates: Vec<Candidate>) -> Policy {
    policy_with_threshold(candidates, 100.0)
}

fn route_request() -> RouteRequest {
    RouteRequest {
        task_type: TASK.to_owned(),
        level: None,
        parent_harness: String::new(),
        parent_mode: "bypass".into(),
        explicit_mode: Some("bypass".into()),
        workdir: "/tmp/w".into(),
        remote: false,
    }
}

struct Env {
    pool: PgPool,
    seed: Seed,
}

impl Env {
    fn owner(&self) -> Uuid {
        self.seed.owner_id
    }

    fn machine(&self) -> Uuid {
        self.seed.machine_id
    }

    async fn set_policy(&self, candidates: Vec<Candidate>) -> TestResult {
        self.set_policy_with_threshold(candidates, 100.0).await
    }

    async fn set_policy_with_threshold(
        &self,
        candidates: Vec<Candidate>,
        threshold: f64,
    ) -> TestResult {
        let mut tx = crate::db::begin(&self.pool).await?;
        routing::save_policy(
            &mut tx,
            self.owner(),
            Some(&policy_with_threshold(candidates, threshold)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn set_capability_budget(&self, auto: bool, delegates: bool) -> TestResult {
        let mut tx = crate::db::begin(&self.pool).await?;
        for account in [ACC_A, ACC_B] {
            let perms =
                go_policy::load_account_permissions_in_tx(&mut tx, self.owner(), account).await?;
            go_policy::save_account_permissions_in_tx(
                &mut tx,
                self.owner(),
                account,
                auto,
                delegates,
                perms.revision,
                Utc::now(),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn save_permissions(
        &self,
        account: &str,
        auto: bool,
        delegates: bool,
    ) -> Result<go_policy::AccountPermissionView, go_policy::GoPolicyError> {
        let mut tx = crate::db::begin(&self.pool).await?;
        let current =
            go_policy::load_account_permissions_in_tx(&mut tx, self.owner(), account).await?;
        let saved = go_policy::save_account_permissions_in_tx(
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
        Ok(saved)
    }

    async fn save_turn_cost(&self, value: i16) -> TestResult {
        let mut tx = crate::db::begin(&self.pool).await?;
        let current = go_policy::load_turn_cost_in_tx(&mut tx, self.owner()).await?;
        go_policy::save_turn_cost_in_tx(&mut tx, self.owner(), value, current.revision, Utc::now())
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn choice_for(
        &self,
        account: &str,
        harness: &str,
        model: &str,
        pricing: crate::go_named::GoPricing,
    ) -> Result<AuthorizedGoChoice, crate::go_named::NamedError> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(crate::go_named::NamedError::Db)?;
        let launch = go_declarations::load_launch_set_in_tx(
            &mut conn,
            self.owner(),
            self.machine(),
            CONNECTION,
            RESTORE,
            harness,
            account,
        )
        .await?
        .ok_or(crate::go_named::NamedError::DeclarationMissing)?;
        Ok(AuthorizedGoChoice::new(
            self.owner(),
            self.machine(),
            harness,
            account,
            launch.profile_id,
            launch.binding_revision,
            launch.account_revision,
            launch.catalog_generation,
            model,
            pricing,
        ))
    }
}

async fn apply_declarations(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    accounts: &[&'static str],
    harnesses: &[&'static str],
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
    let mut launches = Vec::new();
    for harness in harnesses {
        for account in accounts {
            launches.push(GoLaunchDeclaration {
                harness: (*harness).to_owned(),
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
            });
        }
    }
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        connection,
        RESTORE,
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
    account: &str,
) -> Result<go_usage::StartedPoll, Box<dyn std::error::Error + Send + Sync>> {
    let connection = AuthenticatedConnection {
        machine_id: machine,
        connection_id: CONNECTION,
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
            connection,
            restore_generation: RESTORE,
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

async fn publish_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    five: u32,
    weekly: u32,
    monthly: u32,
) -> TestResult {
    {
        let mut tx = crate::db::begin(pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            account,
            PollSource {
                machine_id: machine,
                profile_id: profile_for(account),
                binding_revision: revision_for(account),
            },
            at(0),
        )
        .await?;
        tx.commit().await?;
    }
    let started = start_poll_committed(pool, owner, machine, account).await?;
    publish_started_snapshot(
        pool,
        owner,
        &started,
        [five, weekly, monthly],
        at(2),
        at(6),
        at(300),
    )
    .await
}

async fn publish_started_snapshot(
    pool: &PgPool,
    owner: Uuid,
    started: &go_usage::StartedPoll,
    [five, weekly, monthly]: [u32; 3],
    fetched: DateTime<Utc>,
    received: DateTime<Utc>,
    next_due: DateTime<Utc>,
) -> TestResult {
    let window = |percent: u32, reset: DateTime<Utc>| GoUsagePollWindow {
        status: GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    };
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).expect("positive ms"),
            rolling: Some(window(five, fetched + ChronoDuration::minutes(2))),
            weekly: Some(window(weekly, fetched + ChronoDuration::minutes(2))),
            monthly: Some(window(monthly, fetched + ChronoDuration::minutes(2))),
        }),
        failure: None,
    };
    let mut tx = crate::db::begin(pool).await?;
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: AuthenticatedConnection {
                machine_id: started.source_machine_id,
                connection_id: started.request.connection_id,
            },
            restore_generation: started.request.restore_generation,
            hub_received_at: received,
            next_due_at: next_due,
        },
        &reply,
    )
    .await?;
    assert!(matches!(recorded, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}

async fn fail_poll(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    code: GoUsagePollFailureCode,
) -> TestResult {
    let connection = AuthenticatedConnection {
        machine_id: machine,
        connection_id: CONNECTION,
    };
    let started = start_poll_committed(pool, owner, machine, account).await?;
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: None,
        failure: Some(GoUsagePollFailure {
            code: code as i32,
            retry_after_seconds: None,
        }),
    };
    let mut tx = crate::db::begin(pool).await?;
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection,
            restore_generation: RESTORE,
            hub_received_at: at(6),
            next_due_at: at(300),
        },
        &reply,
    )
    .await?;
    assert!(matches!(recorded, RecordedPollReply::Failed { .. }));
    tx.commit().await?;
    Ok(())
}

async fn setup_declared(
    accounts: &[&'static str],
    harnesses: &[&'static str],
    models: &[&'static str],
) -> Result<Env, Box<dyn std::error::Error + Send + Sync>> {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let has_installation: bool = sqlx::query_scalar("select exists(select 1 from installation)")
        .fetch_one(&pool)
        .await?;
    if !has_installation {
        sqlx::query(
            "insert into installation(installation_id, restore_generation, owner_id)
             values($1,$2,$3)",
        )
        .bind(Uuid::now_v7())
        .bind(RESTORE)
        .bind(seed.owner_id)
        .execute(&pool)
        .await?;
    }
    sqlx::query(
        "update machines set capabilities=array['pilot_v1'], allowed_roots=$2::jsonb where id=$1",
    )
    .bind(seed.machine_id)
    .bind(json!(["/tmp"]).to_string())
    .execute(&pool)
    .await?;
    let mut whitelist = Vec::new();
    for harness in harnesses {
        for model in models {
            whitelist.push(json!({"harness": harness, "model": model}));
        }
    }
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
    let modes = json!(["bypass", "owner", "ask", "read_only"]);
    for harness in harnesses {
        let provider = if *harness == "opencode" {
            "opencode"
        } else {
            "pi"
        };
        sqlx::query(
            "insert into machine_harnesses
               (machine_id,harness,provider,title,settings_midsession,permission_modes,
                models,settings_midsession_effort,account)
             values($1,$2,$3,$2,true,$4,$5,true,'owner')
             on conflict (machine_id,harness) do update set
               provider=excluded.provider, permission_modes=excluded.permission_modes,
               models=excluded.models, account='owner'",
        )
        .bind(seed.machine_id)
        .bind(*harness)
        .bind(provider)
        .bind(&modes)
        .bind(Value::Array(catalog_models.clone()))
        .execute(&pool)
        .await?;
    }
    apply_declarations(
        &pool,
        seed.owner_id,
        seed.machine_id,
        CONNECTION,
        accounts,
        harnesses,
        models,
    )
    .await?;
    Ok(Env { pool, seed })
}

async fn setup(
    accounts: &[&'static str],
    harnesses: &[&'static str],
    models: &[&'static str],
    usage: &[(&str, u32, u32, u32)],
) -> Result<Env, Box<dyn std::error::Error + Send + Sync>> {
    let env = setup_declared(accounts, harnesses, models).await?;
    for account in accounts {
        mark_named(&env.pool, env.owner(), env.machine(), account).await?;
    }
    for account in accounts {
        let (five, weekly, monthly) = usage
            .iter()
            .find(|(name, _, _, _)| *name == *account)
            .map(|(_, five, weekly, monthly)| (*five, *weekly, *monthly))
            .unwrap_or((20, 20, 20));
        publish_snapshot(
            &env.pool,
            env.owner(),
            env.machine(),
            account,
            five,
            weekly,
            monthly,
        )
        .await?;
    }
    env.set_policy(vec![candidate("opencode", MODEL_PAID)])
        .await?;
    Ok(env)
}

async fn preview(
    env: &Env,
    context: &NamedValidationContext,
    intents: &[AccountIntent],
    actor: Actor,
) -> Result<GoRoutePreview, GoAccountError> {
    preview_at(env, context, intents, actor, Utc::now()).await
}

fn template() -> NewConversation {
    NewConversation {
        owner_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        harness: "opencode".into(),
        workdir: "/tmp/w".into(),
        model: MODEL_PAID.into(),
        effort: "medium".into(),
        permission_mode: Some("bypass".into()),
        instruction_profile: None,
        title: Some("Synthetic Go chat".into()),
        color: None,
        group_ids: Vec::new(),
        crunch: crate::conversations::CrunchSetting::default(),
        start: true,
        resume_native_id: None,
        parent: None,
        worktree_source: None,
        branch_from: None,
        canonical_workdir: false,
    }
}

fn initial_input(label: &str) -> InitialGoInput {
    InitialGoInput {
        idempotency_key: format!("go-first-{}-{label}", Uuid::now_v7()),
        content: text("hello"),
        received_at: Utc::now(),
        origin: None,
    }
}

fn route_query(env: &Env, intents: &[AccountIntent], actor: Actor) -> GoRouteQuery {
    GoRouteQuery {
        owner_id: env.owner(),
        machine_id: env.machine(),
        request: route_request(),
        intents: intents.to_vec(),
        actor,
        now: Utc::now(),
        stale: STALE,
        force_busy: Vec::new(),
        schedule_rules: None,
    }
}

async fn place(
    env: &Env,
    context: &NamedValidationContext,
    intents: &[AccountIntent],
    actor: Actor,
    origin: NamedPolicyOrigin,
    approval: Option<ExplicitApprovalUse>,
) -> Result<PlacedGoChat, GoAccountError> {
    let mut tx = crate::db::begin(&env.pool).await?;
    let registry = Registry::new(HubTimers::default());
    let initial = initial_input("place");
    let mut template = template();
    if approval.is_some() {
        sqlx::query("update conversations set memory_domain=null where id=$1")
            .bind(env.seed.conversation_id)
            .execute(&mut *tx)
            .await?;
        template.parent = Some(crate::conversations::ParentLink {
            id: env.seed.conversation_id,
            spawn_depth: 1,
        });
    }
    let result = place_new_chat_in_tx(
        &mut tx,
        PlaceGoChatRequest {
            query: route_query(env, intents, actor),
            origin,
            approval,
            template,
            initial,
            limits: LimitsConfig::default(),
            registry: &registry,
            correlation_id: Uuid::now_v7(),
            context,
        },
    )
    .await;
    match result {
        Ok(placed) => {
            tx.commit().await?;
            Ok(placed)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn activate_execution(env: &Env, execution_id: Uuid) -> TestResult {
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        crate::executions::set_state(&env.pool, execution_id, state, None, Uuid::now_v7()).await?;
    }
    Ok(())
}

async fn dispatch(
    env: &Env,
    context: &NamedValidationContext,
    conversation: Uuid,
) -> Result<crate::delivery::dispatch::DispatchOutcome, sqlx::Error> {
    crate::delivery::dispatch::dispatch_next_with_named_context(
        &env.pool,
        conversation,
        gate(),
        Some(context.clone()),
        Uuid::now_v7(),
    )
    .await
}

async fn command_row(pool: &PgPool, id: Uuid) -> Result<outbox::CommandRow, sqlx::Error> {
    sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

async fn command_snapshot(pool: &PgPool, id: Uuid) -> Result<(String, Value), sqlx::Error> {
    let row = command_row(pool, id).await?;
    Ok((row.kind, row.payload))
}

async fn assignment_count(pool: &PgPool, owner: Uuid, account: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from quota_turn_assignments
          where owner_id=$1 and subscription='opencode' and account=$2",
    )
    .bind(owner)
    .bind(account)
    .fetch_one(pool)
    .await
}

async fn workload(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
) -> Result<crate::quota_turns::TurnWorkload, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, account)
        .map_err(|_| sqlx::Error::Protocol("invalid test pair".into()))?;
    crate::quota_turns::turn_workload_in_tx(&mut conn, owner, &pair).await
}

struct ContinuationInput<'a> {
    conversation: Uuid,
    choice: &'a AuthorizedGoChoice,
    actor: Actor,
    intent: &'a AccountIntent,
    approval: Option<ExplicitApprovalUse>,
    key: &'a str,
    content: &'a str,
    target_effort: Option<&'a str>,
    received_at: DateTime<Utc>,
}

async fn submit_continuation(
    env: &Env,
    context: &NamedValidationContext,
    conversation: Uuid,
    choice: &AuthorizedGoChoice,
    actor: Actor,
    intent: &AccountIntent,
    approval: Option<ExplicitApprovalUse>,
) -> Result<SubmittedInput, GoAccountError> {
    let key = format!("go-next-{}", Uuid::now_v7());
    submit_continuation_with(
        env,
        context,
        ContinuationInput {
            conversation,
            choice,
            actor,
            intent,
            approval,
            key: &key,
            content: "next",
            target_effort: None,
            received_at: Utc::now(),
        },
    )
    .await
}

async fn submit_continuation_with(
    env: &Env,
    context: &NamedValidationContext,
    input: ContinuationInput<'_>,
) -> Result<SubmittedInput, GoAccountError> {
    let req = SubmitInput {
        owner_id: env.owner(),
        conversation_id: input.conversation,
        idempotency_key: input.key.to_owned(),
        content: text(input.content),
        received_at: input.received_at,
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let mut tx = crate::db::begin(&env.pool).await?;
    let result = submit_go_input_in_tx(
        &mut tx,
        SubmitGoInputRequest {
            input: req,
            choice: input.choice,
            actor: input.actor,
            origin: NamedPolicyOrigin::Continuation,
            intent: input.intent.clone(),
            approval: input.approval,
            target_effort: input.target_effort.map(str::to_owned),
            context,
        },
    )
    .await;
    match result {
        Ok(submitted) => {
            tx.commit().await?;
            Ok(submitted)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn claim(
    env: &Env,
    context: &NamedValidationContext,
    command_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let row = command_row(&env.pool, command_id).await?;
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    let claimed =
        outbox::claim_for_send_for_named_context(&env.pool, &row, &capabilities, context.clone())
            .await?;
    Ok(claimed.is_some())
}

#[tokio::test]
async fn permissions_and_turn_cost_defaults_are_closed_and_revisioned() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let perms = go_policy::load_account_permissions_in_tx(&mut tx, env.owner(), ACC_A).await?;
    assert!(!perms.auto_enabled);
    assert!(!perms.delegates_allowed);
    assert_eq!(perms.revision, 0);
    let saved = go_policy::save_account_permissions_in_tx(
        &mut tx,
        env.owner(),
        ACC_A,
        true,
        false,
        0,
        Utc::now(),
    )
    .await?;
    assert_eq!(saved.revision, 1);
    assert!(saved.auto_enabled && !saved.delegates_allowed);
    assert!(matches!(
        go_policy::save_account_permissions_in_tx(
            &mut tx,
            env.owner(),
            ACC_A,
            false,
            true,
            0,
            Utc::now(),
        )
        .await,
        Err(go_policy::GoPolicyError::Conflict(1))
    ));
    let cost = go_policy::load_turn_cost_in_tx(&mut tx, env.owner()).await?;
    assert_eq!(cost.turn_cost, 5);
    assert_eq!(cost.revision, 0);
    assert!(matches!(
        go_policy::save_turn_cost_in_tx(&mut tx, env.owner(), 101, 0, Utc::now()).await,
        Err(go_policy::GoPolicyError::Invalid("turn_cost"))
    ));
    let saved_cost =
        go_policy::save_turn_cost_in_tx(&mut tx, env.owner(), 7, 0, Utc::now()).await?;
    assert_eq!(saved_cost.turn_cost, 7);
    assert_eq!(saved_cost.revision, 1);
    assert!(matches!(
        go_policy::save_turn_cost_in_tx(&mut tx, env.owner(), 5, 0, Utc::now()).await,
        Err(go_policy::GoPolicyError::Conflict(1))
    ));
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn permission_matrix_matches_spec_for_owner_and_delegate() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let owner_explicit = [AccountIntent::Explicit(ACC_A.to_owned())];
    let owner_auto = [AccountIntent::Auto];
    let delegate_no_approval = Actor::Delegate {
        can_request_approval: false,
    };
    let delegate_can_request = Actor::Delegate {
        can_request_approval: true,
    };
    for (auto, delegates, owner_auto_ok, delegate_explicit_ok, delegate_auto_ok) in [
        (false, false, false, false, false),
        (true, false, true, false, false),
        (false, true, false, true, false),
        (true, true, true, true, true),
    ] {
        let saved = env.save_permissions(ACC_A, auto, delegates).await?;
        let _ = saved;
        let explicit = preview(&env, &context, &owner_explicit, Actor::Owner).await?;
        assert_eq!(explicit.chosen_account(), Some(ACC_A));
        let auto_result = preview(&env, &context, &owner_auto, Actor::Owner).await?;
        assert_eq!(
            auto_result.chosen_account().is_some(),
            owner_auto_ok,
            "{auto}/{delegates}"
        );
        let delegate_explicit =
            match preview(&env, &context, &owner_explicit, delegate_no_approval).await {
                Ok(result) => result.chosen_account().is_some(),
                Err(_) => false,
            };
        assert_eq!(
            delegate_explicit, delegate_explicit_ok,
            "{auto}/{delegates}"
        );
        let delegate_auto = match preview(&env, &context, &owner_auto, delegate_no_approval).await {
            Ok(result) => result.chosen_account().is_some(),
            Err(_) => false,
        };
        assert_eq!(delegate_auto, delegate_auto_ok, "{auto}/{delegates}");
        let _ = delegate_can_request;
    }
    Ok(())
}

#[tokio::test]
async fn legacy_path_without_account_intent_never_selects_named_profile() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let result = preview(&env, &context, &[AccountIntent::Absent], Actor::Owner).await?;
    assert_eq!(result.selected_choice, None);
    match &result.decision {
        Ok(decision) => {
            assert_eq!(decision.harness, "opencode");
            assert_eq!(decision.model, MODEL_PAID);
        }
        Err(error) => panic!("legacy route should succeed: {error:?}"),
    }
    let trace = result.candidate("opencode", MODEL_PAID).expect("candidate");
    assert!(trace.accounts.is_empty());
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where owner_id=$1")
            .bind(env.owner())
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(assignments, 0);
    Ok(())
}

#[tokio::test]
async fn explicit_owner_selection_is_exact_and_never_substitutes() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 10, 10, 10), (ACC_B, 80, 80, 80)],
    )
    .await?;
    let context = ctx();
    let selected = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(selected.chosen_account(), Some(ACC_B));
    assert_eq!(
        selected.chosen_price(),
        Some(crate::go_named::GoPricing::Paid)
    );
    let trace = selected
        .candidate("opencode", MODEL_PAID)
        .expect("candidate");
    let account_b = trace
        .accounts
        .iter()
        .find(|entry| entry.account == ACC_B)
        .expect("account b trace");
    assert_eq!(account_b.basis.as_deref(), Some("explicit"));
    assert!(account_b.score.is_none());

    let missing = preview(
        &env,
        &context,
        &[AccountIntent::Explicit("missing".to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(missing.selected_choice, None);
    assert!(matches!(
        missing.decision,
        Err(RouteError::NoExecutor { .. })
    ));

    Ok(())
}

#[tokio::test]
async fn explicit_owner_selection_ignores_k_buffer_and_never_substitutes() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 90, 90, 90), (ACC_B, 10, 10, 10)],
    )
    .await?;
    env.set_policy_with_threshold(vec![candidate("opencode", MODEL_PAID)], 95.0)
        .await?;
    let context = ctx();
    let explicit_tight = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(explicit_tight.chosen_account(), Some(ACC_A));
    let entry = explicit_tight
        .candidate("opencode", MODEL_PAID)
        .expect("candidate")
        .accounts
        .iter()
        .find(|entry| entry.account == ACC_A)
        .expect("a trace");
    assert!(entry.score.is_none());
    Ok(())
}

#[tokio::test]
async fn auto_paid_score_uses_margin_k_and_workload_and_k_zero_keeps_positive_margin() -> TestResult
{
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 94, 90, 80)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let result = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    assert_eq!(result.chosen_account(), Some(ACC_A));
    let account = &result
        .candidate("opencode", MODEL_PAID)
        .expect("candidate")
        .accounts[0];
    let score = account.score.clone().expect("score");
    assert_eq!(score.margin, 6.0);
    assert_eq!(score.k, 5);
    assert_eq!(score.unobserved, 0);
    assert_eq!(score.score, 1.0);
    assert_eq!(account.effective_price.as_deref(), Some("paid"));
    Ok(())
}

#[tokio::test]
async fn auto_k_default_blocks_tiny_margin_but_k_zero_allows_it() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 90, 90, 90), (ACC_B, 90, 90, 90)],
    )
    .await?;
    env.set_policy_with_threshold(vec![candidate("opencode", MODEL_PAID)], 95.0)
        .await?;
    env.save_permissions(ACC_A, true, false).await?;
    env.save_permissions(ACC_B, true, false).await?;
    let context = ctx();
    let refused = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    assert!(matches!(
        refused.decision,
        Err(RouteError::NoExecutor { .. })
    ));
    env.save_turn_cost(0).await?;
    let allowed = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    assert_eq!(allowed.chosen_account(), Some(ACC_A));
    Ok(())
}

#[tokio::test]
async fn unknown_or_unpriced_free_models_resolve_as_paid_not_by_name_suffix() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_UNPRICED_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_UNPRICED_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx_with_book(PriceBook::default(), STALE);
    let result = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    let trace = result
        .candidate("opencode", MODEL_UNPRICED_FREE)
        .expect("candidate");
    assert_eq!(trace.effective_price.as_deref(), Some("paid"));
    assert_eq!(trace.accounts.len(), 1);
    assert_eq!(trace.accounts[0].effective_price.as_deref(), Some("paid"));
    Ok(())
}

#[tokio::test]
async fn missing_auth_stale_and_blocked_free_refuse_fail_closed() -> TestResult {
    let env = setup(&[ACC_A, ACC_B], &["opencode"], &[MODEL_PAID], &[]).await?;
    env.save_permissions(ACC_A, true, true).await?;
    env.save_permissions(ACC_B, true, true).await?;
    fail_poll(
        &env.pool,
        env.owner(),
        env.machine(),
        ACC_A,
        GoUsagePollFailureCode::Unauthorized,
    )
    .await?;
    fail_poll(
        &env.pool,
        env.owner(),
        env.machine(),
        ACC_B,
        GoUsagePollFailureCode::AccessNotConfirmed,
    )
    .await?;
    let context = ctx();
    for account in [ACC_A, ACC_B] {
        let explicit = preview(
            &env,
            &context,
            &[AccountIntent::Explicit(account.to_owned())],
            Actor::Owner,
        )
        .await?;
        assert_eq!(explicit.selected_choice, None, "{account}");
        let trace = explicit
            .candidate("opencode", MODEL_PAID)
            .expect("candidate");
        let entry = trace
            .accounts
            .iter()
            .find(|entry| entry.account == account)
            .expect("account trace");
        assert!(matches!(
            entry.refusal,
            Some(Refusal::HardAccessBlocked(
                HardAccessBlock::AuthUnavailable | HardAccessBlock::AccessDenied
            ))
        ));
    }

    // Пропавшее объявление B закрывает именно его пару, не выбирая A молча для явного B.
    apply_declarations(
        &env.pool,
        env.owner(),
        env.machine(),
        CONNECTION,
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
    )
    .await?;
    let context = ctx();
    let missing = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(missing.selected_choice, None);
    Ok(())
}

#[tokio::test]
async fn stale_auto_paid_snapshot_is_refused() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    env.save_permissions(ACC_A, true, false).await?;
    let stale_ctx = ctx_with_book(price_book(), Duration::from_secs(5));
    let stale = preview(&env, &stale_ctx, &[AccountIntent::Auto], Actor::Owner).await?;
    assert!(matches!(stale.decision, Err(RouteError::NoExecutor { .. })));
    let trace = stale.candidate("opencode", MODEL_PAID).expect("candidate");
    assert!(trace.accounts[0].score.is_none());
    Ok(())
}

#[tokio::test]
async fn free_accounts_compare_by_workload_not_paid_snapshot() -> TestResult {
    let env = setup(&[ACC_A, ACC_B], &["opencode"], &[MODEL_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    env.save_permissions(ACC_B, true, true).await?;
    fail_poll(
        &env.pool,
        env.owner(),
        env.machine(),
        ACC_A,
        GoUsagePollFailureCode::RateLimited,
    )
    .await?;
    let context = ctx();
    let first = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    assert_eq!(first.chosen_account(), Some(ACC_A));
    let chosen = first.selected_choice.expect("choice");
    assert_eq!(chosen.pricing, crate::go_named::GoPricing::Free);
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Auto],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(placed.choice.account, ACC_A);
    let second = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    assert_eq!(second.chosen_account(), Some(ACC_B));
    let trace = second.candidate("opencode", MODEL_FREE).expect("candidate");
    assert_eq!(trace.accounts[0].effective_price.as_deref(), Some("free"));
    Ok(())
}

struct SpawnedPlacements {
    handles: Vec<tokio::task::JoinHandle<Result<PlacedGoChat, String>>>,
}

impl SpawnedPlacements {
    async fn finish(
        &mut self,
        timeout: Duration,
    ) -> Result<Vec<Result<PlacedGoChat, String>>, String> {
        let mut results = Vec::new();
        while let Some(handle) = self.handles.pop() {
            match tokio::time::timeout(timeout, handle).await {
                Ok(Ok(result)) => results.push(result),
                Ok(Err(error)) => {
                    self.abort_remaining().await;
                    return Err(format!("placement task joined with error: {error}"));
                }
                Err(_) => {
                    self.abort_remaining().await;
                    return Err("placement task timed out".into());
                }
            }
        }
        Ok(results)
    }

    async fn abort_remaining(&mut self) {
        while let Some(handle) = self.handles.pop() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

async fn spawn_placement(
    handles: &mut Vec<tokio::task::JoinHandle<Result<PlacedGoChat, String>>>,
    env: &Env,
    context: &NamedValidationContext,
    intents: Vec<AccountIntent>,
    actor: Actor,
) {
    let pool = env.pool.clone();
    let owner = env.owner();
    let machine = env.machine();
    let context = context.clone();
    let handle = tokio::spawn(async move {
        let mut tx = crate::db::begin(&pool)
            .await
            .map_err(|error| error.to_string())?;
        let registry = Registry::new(HubTimers::default());
        let initial = initial_input("concurrent");
        let result = place_new_chat_in_tx(
            &mut tx,
            PlaceGoChatRequest {
                query: GoRouteQuery {
                    owner_id: owner,
                    machine_id: machine,
                    request: route_request(),
                    intents,
                    actor,
                    now: Utc::now(),
                    stale: STALE,
                    force_busy: Vec::new(),
                    schedule_rules: None,
                },
                origin: NamedPolicyOrigin::NewChat,
                approval: None,
                template: template(),
                initial,
                limits: LimitsConfig::default(),
                registry: &registry,
                correlation_id: Uuid::now_v7(),
                context: &context,
            },
        )
        .await;
        match result {
            Ok(placed) => {
                tx.commit().await.map_err(|error| error.to_string())?;
                Ok(placed)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(format!("{error:?}"))
            }
        }
    });
    handles.push(handle);
}

async fn run_concurrent_placements(
    env: &Env,
    count: usize,
    intents: Vec<AccountIntent>,
    actor: Actor,
) -> Result<Vec<Result<PlacedGoChat, String>>, String> {
    let context = ctx();
    let mut handles = Vec::new();
    for _ in 0..count {
        spawn_placement(&mut handles, env, &context, intents.clone(), actor).await;
    }
    let mut spawned = SpawnedPlacements { handles };
    spawned.finish(Duration::from_secs(30)).await
}

async fn count_accounts(results: &[Result<PlacedGoChat, String>]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for placed in results.iter().flatten() {
        *counts.entry(placed.choice.account.clone()).or_insert(0) += 1;
    }
    counts
}

async fn run_five_placements(
    env: &Env,
) -> Result<Vec<Result<PlacedGoChat, String>>, Box<dyn std::error::Error + Send + Sync>> {
    env.set_capability_budget(true, true).await?;
    run_concurrent_placements(env, 5, vec![AccountIntent::Auto], Actor::Owner)
        .await
        .map_err(std::io::Error::other)
        .map_err(Into::into)
}

async fn poll_independence_fixture(env: &Env, account: &str, usage: u32) -> TestResult {
    let mut tx = crate::db::begin(&env.pool).await?;
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    go_usage::request_poll_in_tx(&mut tx, env.owner(), account, now).await?;
    let start = go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: env.owner(),
            account: account.into(),
            connection: AuthenticatedConnection {
                machine_id: env.machine(),
                connection_id: CONNECTION,
            },
            restore_generation: RESTORE,
            reply_deadline: now + ChronoDuration::seconds(30),
        },
        now,
    )
    .await?;
    let PollStart::Started(started) = start else {
        panic!("expected poll for {account}: {start:?}");
    };
    tx.commit().await?;
    let fetched = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&env.pool)
        .await?;
    publish_started_snapshot(
        &env.pool,
        env.owner(),
        &started,
        [usage; 3],
        fetched,
        fetched,
        fetched,
    )
    .await
}

async fn confirmed_balancing_pair(
    b_usage: u32,
) -> Result<Env, Box<dyn std::error::Error + Send + Sync>> {
    use crate::go_sources::{
        self, GoConversionConfirmBody, GoConversionKind, GoConversionPreviewBody,
    };

    let env = setup_declared(&[ACC_A, ACC_B], &["opencode"], &[MODEL_PAID]).await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let now = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    go_usage::reconcile_declared_sources_in_tx(&mut tx, env.owner(), env.machine(), &[], now)
        .await?;
    tx.commit().await?;

    // Оба подтверждения должны предшествовать первому назначению хода.
    let limits = LimitsConfig::default();
    for (account, usage) in [(ACC_A, 60), (ACC_B, b_usage)] {
        poll_independence_fixture(&env, account, usage).await?;
        let preview = go_sources::preview_conversion(
            &env.pool,
            env.owner(),
            &GoConversionPreviewBody {
                kind: GoConversionKind::Fresh,
                account: account.into(),
                polling_machine_id: env.machine(),
                legacy_scopes: vec![],
            },
            Utc::now(),
            &limits,
        )
        .await?;
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        let mut tx = crate::db::begin(&env.pool).await?;
        go_sources::confirm_conversion_in_tx(
            &mut tx,
            env.owner(),
            &GoConversionConfirmBody {
                same_subscription: false,
                preview_id: preview.preview_id,
                confirmation_id: preview.confirmation_id,
                kind: preview.kind,
                account: preview.account,
                expected: preview.expected,
            },
            Utc::now(),
            &limits,
        )
        .await?;
        tx.commit().await?;
        poll_independence_fixture(&env, account, usage).await?;
    }
    let separated: bool = sqlx::query_scalar(
        "select exists(
           select 1 from go_confirmed_source_edges e
           join go_confirmed_source_pins a on a.id=e.earlier_pin
           join go_confirmed_source_pins b on b.id=e.later_pin
           where e.owner_id=$1 and e.restore_generation=$2
             and a.account=$3 and a.profile_id=$4
             and b.account=$5 and b.profile_id=$6
         )",
    )
    .bind(env.owner())
    .bind(RESTORE)
    .bind(ACC_A)
    .bind(profile_for(ACC_A))
    .bind(ACC_B)
    .bind(profile_for(ACC_B))
    .fetch_one(&env.pool)
    .await?;
    assert!(
        separated,
        "owner confirmation did not record source independence"
    );
    env.set_policy(vec![candidate("opencode", MODEL_PAID)])
        .await?;
    Ok(env)
}

#[tokio::test]
async fn concurrent_auto_placements_40_38_give_3_to_2() -> TestResult {
    let env = confirmed_balancing_pair(62).await?;
    let results = run_five_placements(&env).await?;
    assert!(results.iter().all(|result| result.is_ok()), "{results:?}");
    let counts = count_accounts(&results).await;
    assert_eq!(counts.get(ACC_A).copied().unwrap_or(0), 3, "{counts:?}");
    assert_eq!(counts.get(ACC_B).copied().unwrap_or(0), 2, "{counts:?}");
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 3);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_B).await?, 2);
    Ok(())
}

#[tokio::test]
async fn concurrent_auto_placements_40_34_give_3_to_2() -> TestResult {
    let env = confirmed_balancing_pair(66).await?;
    let results = run_five_placements(&env).await?;
    assert!(results.iter().all(|result| result.is_ok()), "{results:?}");
    let counts = count_accounts(&results).await;
    assert_eq!(counts.get(ACC_A).copied().unwrap_or(0), 3, "{counts:?}");
    assert_eq!(counts.get(ACC_B).copied().unwrap_or(0), 2, "{counts:?}");
    Ok(())
}

async fn assert_balancing_without_independence(b_usage: u32, b_margin: f64) -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 60, 60, 60), (ACC_B, b_usage, b_usage, b_usage)],
    )
    .await?;
    let results = run_five_placements(&env).await?;
    assert!(results.iter().all(|result| result.is_ok()), "{results:?}");
    let counts = count_accounts(&results).await;
    assert_eq!(counts.get(ACC_A), Some(&5));
    assert_eq!(counts.get(ACC_B), None);
    let mut observed = Vec::new();
    for placed in results.into_iter().flatten() {
        let candidate = placed
            .candidates
            .iter()
            .find(|trace| trace.model == MODEL_PAID)
            .expect("paid route");
        let a = candidate
            .accounts
            .iter()
            .find(|trace| trace.account == ACC_A)
            .and_then(|trace| trace.score.as_ref())
            .expect("A score");
        let b = candidate
            .accounts
            .iter()
            .find(|trace| trace.account == ACC_B)
            .and_then(|trace| trace.score.as_ref())
            .expect("B score");
        assert_eq!((a.margin, b.margin, a.k, b.k), (40.0, b_margin, 5, 5));
        assert_eq!((a.historical_paid, b.active_paid), (0, 0));
        assert_eq!(b.historical_paid, a.active_paid);
        observed.push((a.active_paid, a.score, b.score));
    }
    observed.sort_by_key(|(active, _, _)| *active);
    let expected = (0_u32..5)
        .map(|already_assigned| {
            let cost = f64::from(5 * (already_assigned + 1));
            (u64::from(already_assigned), 40.0 - cost, b_margin - cost)
        })
        .collect::<Vec<_>>();
    assert_eq!(observed, expected);
    Ok(())
}

#[tokio::test]
async fn concurrent_auto_placements_40_38_without_independence_give_5_to_0() -> TestResult {
    assert_balancing_without_independence(62, 38.0).await
}

#[tokio::test]
async fn concurrent_auto_placements_40_34_without_independence_give_5_to_0() -> TestResult {
    assert_balancing_without_independence(66, 34.0).await
}

#[tokio::test]
async fn concurrent_auto_placements_40_8_give_5_to_0() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 60, 60, 60), (ACC_B, 92, 92, 92)],
    )
    .await?;
    let results = run_five_placements(&env).await?;
    assert!(results.iter().all(|result| result.is_ok()), "{results:?}");
    let counts = count_accounts(&results).await;
    assert_eq!(counts.get(ACC_A).copied().unwrap_or(0), 5);
    assert_eq!(counts.get(ACC_B).copied().unwrap_or(0), 0);
    Ok(())
}

#[tokio::test]
async fn concurrent_auto_placements_8_2_allow_only_one() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 92, 92, 92), (ACC_B, 98, 98, 98)],
    )
    .await?;
    env.set_capability_budget(true, true).await?;
    let results = run_concurrent_placements(&env, 3, vec![AccountIntent::Auto], Actor::Owner)
        .await
        .map_err(std::io::Error::other)?;
    let successes: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().ok())
        .collect();
    assert_eq!(successes.len(), 1, "{results:?}");
    assert_eq!(successes[0].choice.account, ACC_A);
    Ok(())
}

#[tokio::test]
async fn concurrent_auto_placements_prefer_70_over_30_headroom_and_parallel_limit() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 30, 30, 30), (ACC_B, 70, 70, 70)],
    )
    .await?;
    env.set_capability_budget(true, true).await?;
    let results = run_concurrent_placements(&env, 3, vec![AccountIntent::Auto], Actor::Owner)
        .await
        .map_err(std::io::Error::other)?;
    let counts = count_accounts(&results).await;
    assert_eq!(counts.get(ACC_A).copied().unwrap_or(0), 3);
    Ok(())
}

#[tokio::test]
async fn parallel_capacity_blocks_explicit_and_auto_moves_to_free_account() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 30, 30, 30), (ACC_B, 70, 70, 70)],
    )
    .await?;
    env.set_capability_budget(true, true).await?;
    let mut policy = policy(vec![candidate("opencode", MODEL_PAID)]);
    policy
        .max_parallel
        .insert(format!("opencode/{MODEL_PAID}"), 1);
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        routing::save_policy(&mut tx, env.owner(), Some(&policy), None).await?;
        tx.commit().await?;
    }
    let first = place(
        &env,
        &ctx(),
        &[AccountIntent::Auto],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(first.choice.account, ACC_A);
    let explicit = preview(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    )
    .await?;
    match &explicit.decision {
        Err(RouteError::NoExecutor { considered, .. }) => {
            assert!(
                considered
                    .iter()
                    .any(|entry| entry.verdict == "parallel_busy")
            );
        }
        other => panic!("expected no executor from parallel limit, got {other:?}"),
    }
    let auto = preview(&env, &ctx(), &[AccountIntent::Auto], Actor::Owner).await?;
    assert_eq!(auto.chosen_account(), Some(ACC_B));
    Ok(())
}

async fn wait_blocked_by(pool: &PgPool, holder_pid: i32) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname=current_database() and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await
            .map_err(|error| error.to_string())?;
            if waiting >= 1 {
                return Ok(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| "placement never blocked on owner lock".to_owned())?
}

async fn pair_advisory_free(pool: &PgPool, owner: Uuid, account: &str) -> Result<bool, String> {
    let mut tx = crate::db::begin(pool)
        .await
        .map_err(|error| error.to_string())?;
    let held: bool = sqlx::query_scalar(
        "select pg_try_advisory_xact_lock(hashtextextended(
            'canterlot:limit-pair:' || $1::text || ':opencode:' || $2, 0))",
    )
    .bind(owner)
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| error.to_string())?;
    tx.rollback().await.map_err(|error| error.to_string())?;
    Ok(held)
}

async fn row_locked_nowait(pool: &PgPool, table: &str, id: Uuid) -> Result<bool, String> {
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    let sql = match table {
        "machine" => "select id from machines where id=$1 for update nowait",
        _ => return Err("unknown table".into()),
    };
    match sqlx::query(sql).bind(id).fetch_optional(&mut *conn).await {
        Ok(_) => Ok(false),
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => Ok(true),
        Err(error) => Err(error.to_string()),
    }
}

#[tokio::test]
async fn concurrent_placement_waits_on_owner_before_pairs_and_machine_with_pg_barriers()
-> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    env.set_capability_budget(true, true).await?;
    let mut holder = crate::db::begin(&env.pool).await?;
    crate::conversations::lock_owner(&mut holder, env.owner()).await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let context = ctx();
    let mut handles = Vec::new();
    spawn_placement(
        &mut handles,
        &env,
        &context,
        vec![AccountIntent::Auto],
        Actor::Owner,
    )
    .await;
    let mut spawned = SpawnedPlacements { handles };
    if let Err(error) = wait_blocked_by(&env.pool, holder_pid).await {
        let _ = holder.rollback().await;
        spawned.abort_remaining().await;
        return Err(std::io::Error::other(error).into());
    }
    if !pair_advisory_free(&env.pool, env.owner(), ACC_A).await? {
        let _ = holder.rollback().await;
        spawned.abort_remaining().await;
        return Err("placement took pair before owner lock".into());
    }
    if row_locked_nowait(&env.pool, "machine", env.machine()).await? {
        let _ = holder.rollback().await;
        spawned.abort_remaining().await;
        return Err("placement took machine before owner lock".into());
    }
    holder.commit().await?;
    let results = spawned
        .finish(Duration::from_secs(30))
        .await
        .map_err(std::io::Error::other)?;
    assert_eq!(results.len(), 1);
    assert!(results[0].is_ok(), "{:?}", results[0].as_ref().err());
    Ok(())
}

#[tokio::test]
async fn placement_registers_turn_assignment_before_dispatch_without_double_count() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Auto],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let exec = placed
        .created
        .execution
        .as_ref()
        .expect("started execution");
    let before = workload(&env.pool, env.owner(), ACC_A).await?;
    assert_eq!(
        before.active_paid, 1,
        "placement must count one assigned turn"
    );
    let start_assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where turn_id=$1")
            .bind(exec.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(start_assignments, 0, "start alone is not a second turn");
    let first_assignments: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where turn_id=$1 and state='assigned'",
    )
    .bind(placed.submitted.command_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(first_assignments, 1);

    activate_execution(&env, exec.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}'
          where id=$1 and kind='go_start' and delivery_state<>'completed'",
    )
    .bind(exec.command_id)
    .execute(&env.pool)
    .await?;
    let dispatched = dispatch(&env, &context, placed.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, .. }
            if command_id == placed.submitted.command_id
    ));
    let after = workload(&env.pool, env.owner(), ACC_A).await?;
    assert_eq!(
        after.active_paid, 1,
        "dispatch must not create a second assignment"
    );
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where owner_id=$1 and conversation_id=$2",
    )
    .bind(env.owner())
    .bind(placed.created.conversation_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(rows, 1);
    let state: String =
        sqlx::query_scalar("select state from quota_turn_assignments where turn_id=$1")
            .bind(placed.submitted.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(state, "assigned");

    // Продолжение в существующем чате тоже регистрирует назначение до выдачи.
    let submitted = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        Actor::Owner,
        &AccountIntent::Explicit(ACC_A.to_owned()),
        None,
    )
    .await?;
    let continuation: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where turn_id=$1 and state='assigned'",
    )
    .bind(submitted.command_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(continuation, 1);
    Ok(())
}

#[tokio::test]
async fn named_input_idempotency_conflict_preserves_assignment_and_unused_approval() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID, MODEL_ALT], &[]).await?;
    let context = ctx();
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let conversation = placed.created.conversation_id;
    let owner_intent = AccountIntent::Explicit(ACC_A.to_owned());
    let first = submit_continuation_with(
        &env,
        &context,
        ContinuationInput {
            conversation,
            choice: &placed.choice,
            actor: Actor::Owner,
            intent: &owner_intent,
            approval: None,
            key: "fixed-key",
            content: "stable body",
            target_effort: Some("high"),
            received_at: at(10),
        },
    )
    .await?;
    let commands_before: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let inputs_before: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let assignments_before: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where owner_id=$1 and conversation_id=$2",
    )
    .bind(env.owner())
    .bind(conversation)
    .fetch_one(&env.pool)
    .await?;
    let (pending_before, rev_before): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let row_before = command_snapshot(&env.pool, first.command_id).await?;
    let binding_before = {
        let mut conn = env.pool.acquire().await?;
        crate::go_named::command_binding_in_tx(&mut conn, first.command_id)
            .await?
            .expect("original binding")
    };
    let assignment_before: (String, Option<Uuid>, Option<i64>) = sqlx::query_as(
        "select state, completed_at, completion_seq from quota_turn_assignments where turn_id=$1",
    )
    .bind(first.command_id)
    .fetch_one(&env.pool)
    .await?;
    let stored_before: (String, Vec<u8>, Value) = sqlx::query_as(
        "select operation, request_hash, response from idempotency_keys
          where owner_id=$1 and key=$2",
    )
    .bind(env.owner())
    .bind("fixed-key")
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(pending_before["effort"], json!("high"));
    assert_eq!(rev_before, 1);

    let approval = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let approval = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            &ExplicitApprovalRequest {
                requester_conversation_id: env.seed.conversation_id,
                operation_key: "idem-conflict-approval".to_owned(),
                target_conversation_id: Some(conversation),
            },
            &placed.choice,
            Utc::now(),
        )
        .await?;
        let granted = go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            approval.approval_id,
            true,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        granted
    };
    // Тот же ключ и текст, другое явное усилие: конфликт до регистрации и без
    // расходования выданного одобрения делегата.
    let changed_effort = submit_continuation_with(
        &env,
        &context,
        ContinuationInput {
            conversation,
            choice: &placed.choice,
            actor: Actor::Delegate {
                can_request_approval: true,
            },
            intent: &owner_intent,
            approval: Some(ExplicitApprovalUse {
                approval_id: approval.approval_id,
                requester_conversation_id: env.seed.conversation_id,
                operation_key: "idem-conflict-approval".to_owned(),
            }),
            key: "fixed-key",
            content: "stable body",
            target_effort: Some("medium"),
            received_at: at(20),
        },
    )
    .await;
    assert!(matches!(
        changed_effort,
        Err(GoAccountError::Named(
            crate::go_named::NamedError::ImmutableConflict("idempotency")
        ))
    ));
    let alt_choice = env
        .choice_for(
            ACC_A,
            "opencode",
            MODEL_ALT,
            crate::go_named::GoPricing::Paid,
        )
        .await?;
    // Тот же профиль и тариф, другая модель — тоже конфликт изменённого намерения.
    let changed_model = submit_continuation_with(
        &env,
        &context,
        ContinuationInput {
            conversation,
            choice: &alt_choice,
            actor: Actor::Owner,
            intent: &owner_intent,
            approval: None,
            key: "fixed-key",
            content: "stable body",
            target_effort: Some("high"),
            received_at: at(20),
        },
    )
    .await;
    assert!(matches!(
        changed_model,
        Err(GoAccountError::Named(
            crate::go_named::NamedError::ImmutableConflict("idempotency")
        ))
    ));

    let commands_after: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let inputs_after: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let assignments_after: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where owner_id=$1 and conversation_id=$2",
    )
    .bind(env.owner())
    .bind(conversation)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(commands_after, commands_before);
    assert_eq!(inputs_after, inputs_before);
    assert_eq!(assignments_after, assignments_before);
    let (pending_after, rev_after): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(pending_after, pending_before);
    assert_eq!(rev_after, rev_before);
    assert_eq!(
        command_snapshot(&env.pool, first.command_id).await?,
        row_before
    );
    let binding_after = {
        let mut conn = env.pool.acquire().await?;
        crate::go_named::command_binding_in_tx(&mut conn, first.command_id)
            .await?
            .expect("original binding")
    };
    assert_eq!(binding_after, binding_before);
    let assignment_after: (String, Option<Uuid>, Option<i64>) = sqlx::query_as(
        "select state, completed_at, completion_seq from quota_turn_assignments where turn_id=$1",
    )
    .bind(first.command_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(assignment_after, assignment_before);
    let stored_after: (String, Vec<u8>, Value) = sqlx::query_as(
        "select operation, request_hash, response from idempotency_keys
          where owner_id=$1 and key=$2",
    )
    .bind(env.owner())
    .bind("fixed-key")
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(stored_after, stored_before);
    let approval_after = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let loaded =
            go_policy::load_explicit_approval_in_tx(&mut tx, env.owner(), approval.approval_id)
                .await?
                .expect("approval");
        tx.rollback().await?;
        loaded
    };
    assert_eq!(approval_after.state, "granted");
    assert!(approval_after.consumed_at.is_none());
    assert!(approval_after.consumed_turn_id.is_none());
    assert!(approval_after.consumed_conversation_id.is_none());
    Ok(())
}

#[tokio::test]
async fn named_input_retry_after_acknowledgement_keeps_command_and_assignment_once() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let conversation = placed.created.conversation_id;
    let execution = placed.created.execution.as_ref().expect("execution");
    activate_execution(&env, execution.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(execution.command_id)
    .execute(&env.pool)
    .await?;
    assert!(matches!(
        dispatch(&env, &context, conversation).await?,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, .. }
            if command_id == placed.submitted.command_id
    ));
    for receipt in [
        crate::delivery::receipts::InputReceipt::Stored,
        crate::delivery::receipts::InputReceipt::TransmissionStarted,
        crate::delivery::receipts::InputReceipt::Accepted,
    ] {
        crate::delivery::receipts::apply_input_receipt(
            &env.pool,
            placed.submitted.command_id,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    crate::delivery::receipts::apply_run_finished(
        &env.pool,
        execution.execution_id,
        placed.submitted.command_id,
        Uuid::now_v7(),
    )
    .await?;

    let owner_intent = AccountIntent::Explicit(ACC_A.to_owned());
    let first = submit_continuation_with(
        &env,
        &context,
        ContinuationInput {
            conversation,
            choice: &placed.choice,
            actor: Actor::Owner,
            intent: &owner_intent,
            approval: None,
            key: "ack-retry",
            content: "retry body",
            target_effort: Some("high"),
            received_at: at(10),
        },
    )
    .await?;
    assert!(matches!(
        dispatch(&env, &context, conversation).await?,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, attempt: 1, .. }
            if command_id == first.command_id
    ));
    for receipt in [
        crate::delivery::receipts::InputReceipt::Stored,
        crate::delivery::receipts::InputReceipt::TransmissionStarted,
        crate::delivery::receipts::InputReceipt::Accepted,
    ] {
        crate::delivery::receipts::apply_input_receipt(
            &env.pool,
            first.command_id,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    crate::delivery::receipts::apply_run_finished(
        &env.pool,
        execution.execution_id,
        first.command_id,
        Uuid::now_v7(),
    )
    .await?;
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(effort, "high");
    assert!(pending.get("effort").is_none());
    let commands_before: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let inputs_before: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let assignments_before: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where owner_id=$1 and conversation_id=$2",
    )
    .bind(env.owner())
    .bind(conversation)
    .fetch_one(&env.pool)
    .await?;
    let row_before = command_snapshot(&env.pool, first.command_id).await?;
    let stored_before: (Vec<u8>, Value) = sqlx::query_as(
        "select request_hash, response from idempotency_keys where owner_id=$1 and key=$2",
    )
    .bind(env.owner())
    .bind("ack-retry")
    .fetch_one(&env.pool)
    .await?;

    // Точный повтор после подтверждения хода возвращает прежнюю команду и
    // назначение один раз, хотя действующее усилие беседы уже изменилось.
    let replay = submit_continuation_with(
        &env,
        &context,
        ContinuationInput {
            conversation,
            choice: &placed.choice,
            actor: Actor::Owner,
            intent: &owner_intent,
            approval: None,
            key: "ack-retry",
            content: "retry body",
            target_effort: Some("high"),
            received_at: at(30),
        },
    )
    .await?;
    assert_eq!(replay, first);
    let commands_after: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let inputs_after: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    let assignments_after: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where owner_id=$1 and conversation_id=$2",
    )
    .bind(env.owner())
    .bind(conversation)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(commands_after, commands_before);
    assert_eq!(inputs_after, inputs_before);
    assert_eq!(assignments_after, assignments_before);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from quota_turn_assignments where turn_id=$1",
        )
        .bind(first.command_id)
        .fetch_one(&env.pool)
        .await?,
        1
    );
    assert_eq!(
        command_snapshot(&env.pool, first.command_id).await?,
        row_before
    );
    let stored_after: (Vec<u8>, Value) = sqlx::query_as(
        "select request_hash, response from idempotency_keys where owner_id=$1 and key=$2",
    )
    .bind(env.owner())
    .bind("ack-retry")
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(stored_after, stored_before);
    let (model_after, effort_after, pending_after): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model_after, MODEL_PAID);
    assert_eq!(effort_after, "high");
    assert!(pending_after.get("effort").is_none());

    // После подтверждения изменённое явное усилие всё ещё конфликт, а не stale success.
    assert!(matches!(
        submit_continuation_with(
            &env,
            &context,
            ContinuationInput {
                conversation,
                choice: &placed.choice,
                actor: Actor::Owner,
                intent: &owner_intent,
                approval: None,
                key: "ack-retry",
                content: "retry body",
                target_effort: Some("medium"),
                received_at: at(30),
            },
        )
        .await,
        Err(GoAccountError::Named(
            crate::go_named::NamedError::ImmutableConflict("idempotency")
        ))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from commands where conversation_id=$1",)
            .bind(conversation)
            .fetch_one(&env.pool)
            .await?,
        commands_before
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from quota_turn_assignments where owner_id=$1 and conversation_id=$2",
        )
        .bind(env.owner())
        .bind(conversation)
        .fetch_one(&env.pool)
        .await?,
        assignments_before
    );
    Ok(())
}

#[tokio::test]
async fn cross_harness_workload_is_one_shared_pair_counter() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode", "pi"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20)],
    )
    .await?;
    env.set_capability_budget(true, true).await?;
    env.set_policy(vec![
        candidate("pi", MODEL_PAID),
        candidate("opencode", MODEL_PAID),
    ])
    .await?;
    let context = ctx();
    let pi = place(
        &env,
        &context,
        &[
            AccountIntent::Explicit(ACC_A.to_owned()),
            AccountIntent::Absent,
        ],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(pi.choice.harness, "pi");
    let first = workload(&env.pool, env.owner(), ACC_A).await?;
    assert_eq!(first.active_paid, 1);

    env.set_policy(vec![candidate("opencode", MODEL_PAID)])
        .await?;
    let result = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    assert_eq!(result.chosen_account(), Some(ACC_A));
    let trace = result.candidate("opencode", MODEL_PAID).expect("candidate");
    let score = trace.accounts[0].score.clone().expect("score");
    assert_eq!(
        score.active_paid, 1,
        "pi turn must count for opencode selection"
    );
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Auto],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(placed.choice.harness, "opencode");
    let after = workload(&env.pool, env.owner(), ACC_A).await?;
    assert_eq!(after.active_paid, 2);
    Ok(())
}

#[tokio::test]
async fn one_time_explicit_delegate_approval_pins_target_and_is_consumed_once() -> TestResult {
    let env = setup(&[ACC_A, ACC_B], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let delegate = Actor::Delegate {
        can_request_approval: true,
    };
    let choice_b = env
        .choice_for(
            ACC_B,
            "opencode",
            MODEL_PAID,
            crate::go_named::GoPricing::Paid,
        )
        .await?;

    let before = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        delegate,
    )
    .await?;
    assert_eq!(before.selected_choice, None);
    let entry = before
        .candidate("opencode", MODEL_PAID)
        .expect("candidate")
        .accounts
        .iter()
        .find(|entry| entry.account == ACC_B)
        .expect("b trace");
    assert_eq!(entry.refusal, Some(Refusal::ApprovalRequired));

    let approval = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let approval = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            &ExplicitApprovalRequest {
                requester_conversation_id: env.seed.conversation_id,
                operation_key: "spawn-approval-1".to_owned(),
                target_conversation_id: None,
            },
            &choice_b,
            Utc::now(),
        )
        .await?;
        assert_eq!(approval.state, "pending");
        let granted = go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            approval.approval_id,
            true,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        granted
    };
    assert_eq!(approval.state, "granted");
    let approval_use = ExplicitApprovalUse {
        approval_id: approval.approval_id,
        requester_conversation_id: env.seed.conversation_id,
        operation_key: "spawn-approval-1".to_owned(),
    };

    // Авто не становится разрешённым из-за разовой карточки явного выбора.
    let auto = preview(
        &env,
        &context,
        &[AccountIntent::Auto],
        Actor::Delegate {
            can_request_approval: true,
        },
    )
    .await?;
    assert_eq!(auto.selected_choice, None);

    // Одобрение B не подменяет явный выбор A.
    let other = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        delegate,
    )
    .await?;
    assert_eq!(other.selected_choice, None);

    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        delegate,
        NamedPolicyOrigin::NewChat,
        Some(approval_use.clone()),
    )
    .await?;
    assert_eq!(placed.choice.account, ACC_B);
    assert_eq!(placed.approval_id, Some(approval.approval_id));
    let consumed = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let loaded =
            go_policy::load_explicit_approval_in_tx(&mut tx, env.owner(), approval.approval_id)
                .await?
                .expect("approval");
        tx.rollback().await?;
        loaded
    };
    assert_eq!(consumed.state, "consumed");
    assert_eq!(
        consumed.consumed_conversation_id,
        Some(placed.created.conversation_id)
    );
    assert_eq!(consumed.consumed_turn_id, Some(placed.submitted.command_id));
    assert_eq!(
        consumed.consumed_start_command_id,
        placed
            .created
            .execution
            .as_ref()
            .map(|execution| execution.command_id)
    );

    let replay = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        delegate,
        NamedPolicyOrigin::NewChat,
        Some(approval_use),
    )
    .await;
    assert!(replay.is_err(), "one-time approval must not place twice");
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_B).await?, 1);
    Ok(())
}

#[tokio::test]
async fn revocation_after_queue_and_outbox_blocks_issuance_without_moving_chat() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let delegate = Actor::Delegate {
        can_request_approval: false,
    };
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Auto],
        delegate,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let exec = placed.created.execution.as_ref().expect("execution");
    activate_execution(&env, exec.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(exec.command_id)
    .execute(&env.pool)
    .await?;
    env.save_permissions(ACC_A, true, false).await?;
    let blocked = dispatch(&env, &context, placed.created.conversation_id).await?;
    assert!(matches!(
        blocked,
        crate::delivery::dispatch::DispatchOutcome::Blocked(reasons)
            if reasons.iter().any(|reason| matches!(reason, BlockReason::NamedBinding("policy_refused")))
    ));
    let attempt: i32 = sqlx::query_scalar("select dispatch_attempt from commands where id=$1")
        .bind(placed.submitted.command_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(attempt, 0);
    let chat: (String, String) = sqlx::query_as(
        "select account, current_binding_revision::text from go_chat_bindings where conversation_id=$1",
    )
    .bind(placed.created.conversation_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(chat.0, ACC_A);

    // Возвращаем право, выдаём команду, затем снова отзываем до выдачи outbox.
    env.save_permissions(ACC_A, true, true).await?;
    let second = place(
        &env,
        &context,
        &[AccountIntent::Auto],
        delegate,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let exec2 = second.created.execution.as_ref().expect("execution");
    activate_execution(&env, exec2.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(exec2.command_id)
    .execute(&env.pool)
    .await?;
    let dispatched = dispatch(&env, &context, second.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { .. }
    ));
    assert!(claim(&env, &context, second.submitted.command_id).await?);
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(second.submitted.command_id)
        .execute(&env.pool)
        .await?;
    env.save_permissions(ACC_A, true, false).await?;
    assert!(
        !claim(&env, &context, second.submitted.command_id).await?,
        "revoked delegate must not issue pending command"
    );
    let claimed_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(second.submitted.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(claimed_at, None);
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(second.submitted.input_id)
        .fetch_one(&env.pool)
        .await?;
    assert_ne!(input_state, "transmitting");
    assert!(
        sqlx::query::<sqlx::Postgres>(
            "select 1 from go_chat_bindings where conversation_id=$1 and account=$2",
        )
        .bind(second.created.conversation_id)
        .bind(ACC_A)
        .fetch_optional(&env.pool)
        .await?
        .is_some()
    );
    Ok(())
}

async fn placed_and_dispatched(
    env: &Env,
    ctx: &NamedValidationContext,
    model: &str,
) -> Result<(AuthorizedGoChoice, Uuid, Uuid), Box<dyn std::error::Error + Send + Sync>> {
    env.set_policy(vec![candidate("opencode", model)]).await?;
    env.save_permissions(ACC_A, true, true).await?;
    let placed = place(
        env,
        ctx,
        &[AccountIntent::Auto],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await
    .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    let exec = placed.created.execution.as_ref().expect("execution");
    activate_execution(env, exec.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(exec.command_id)
    .execute(&env.pool)
    .await?;
    let dispatched = dispatch(env, ctx, placed.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { .. }
    ));
    Ok((
        placed.choice,
        placed.created.conversation_id,
        placed.submitted.command_id,
    ))
}

#[tokio::test]
async fn price_change_from_free_to_paid_stops_pending_issuance() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_FREE], &[]).await?;
    let context = ctx();
    let (choice, _conversation, command_id) =
        placed_and_dispatched(&env, &context, MODEL_FREE).await?;
    assert_eq!(choice.pricing, crate::go_named::GoPricing::Free);
    assert!(claim(&env, &context, command_id).await?);
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(command_id)
        .execute(&env.pool)
        .await?;
    let paid_authority = ctx_with_book(PriceBook::default(), STALE);
    assert!(
        !claim(&env, &paid_authority, command_id).await?,
        "repriced free->paid must stop pending free assignment"
    );
    Ok(())
}

#[tokio::test]
async fn model_profile_and_connection_changes_stop_pending_issuance() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let (_choice, conversation, command_id) =
        placed_and_dispatched(&env, &context, MODEL_PAID).await?;
    sqlx::query("update conversations set model=$2 where id=$1")
        .bind(conversation)
        .bind(MODEL_FREE)
        .execute(&env.pool)
        .await?;
    assert!(!claim(&env, &context, command_id).await?);
    sqlx::query("update conversations set model=$2 where id=$1")
        .bind(conversation)
        .bind(MODEL_PAID)
        .execute(&env.pool)
        .await?;
    assert!(claim(&env, &context, command_id).await?);
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(command_id)
        .execute(&env.pool)
        .await?;

    let changed_profile = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_9999);
    let changed_revision = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_9998);
    let mut tx = crate::db::begin(&env.pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        env.owner(),
        env.machine(),
        CONNECTION,
        RESTORE,
        true,
        Some(&GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![GoSourceDeclaration {
                account: ACC_A.to_owned(),
                profile_id: changed_profile.to_string(),
                binding_revision: changed_revision.to_string(),
                source_state: GoSourceState::Ready as i32,
            }],
            launches: vec![GoLaunchDeclaration {
                harness: "opencode".into(),
                account: ACC_A.to_owned(),
                profile_id: changed_profile.to_string(),
                binding_revision: changed_revision.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.to_owned()],
                model_details: vec![canterlot_proto::worker::v1::GoLaunchModel {
                    model: MODEL_PAID.to_owned(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                }],
            }],
        }),
        at(0),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    assert!(!claim(&env, &context, command_id).await?);
    Ok(())
}

#[tokio::test]
async fn connection_change_stops_pending_issuance_until_fresh_snapshot() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let (_choice, _conversation, command_id) =
        placed_and_dispatched(&env, &context, MODEL_PAID).await?;
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(command_id)
        .execute(&env.pool)
        .await?;
    apply_declarations(
        &env.pool,
        env.owner(),
        env.machine(),
        CONNECTION_B,
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
    )
    .await?;
    assert!(
        !claim(&env, &context, command_id).await?,
        "stale connection context must not issue command"
    );
    let new_context = ctx_on(CONNECTION_B, price_book(), STALE);
    assert!(!claim(&env, &new_context, command_id).await?);
    Ok(())
}

const MODEL_ALT: &str = "opencode-go/deepseek-v4-pro";

async fn preview_at(
    env: &Env,
    context: &NamedValidationContext,
    intents: &[AccountIntent],
    actor: Actor,
    now: DateTime<Utc>,
) -> Result<GoRoutePreview, GoAccountError> {
    let mut tx = crate::db::begin(&env.pool).await?;
    let mut query = route_query(env, intents, actor);
    query.now = now;
    let result = preview_go_route_in_tx(&mut tx, &query, context).await;
    let _ = tx.rollback().await;
    result
}

#[tokio::test]
async fn named_profile_ignores_ambient_catalog_alias_and_auth_required() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20), (ACC_B, 20, 20, 20)],
    )
    .await?;
    env.set_capability_budget(true, true).await?;
    // Старый общий каталог знает только другую модель, а его вход потерян.
    sqlx::query(
        "update machine_harnesses
            set models=$2::jsonb, auth_required='[{\"provider\":\"opencode-go\",\"reason\":\"logged_out\"}]'::jsonb
          where machine_id=$1 and harness='opencode'",
    )
    .bind(env.machine())
    .bind(json!([{"id":"opencode-go/some-other-model","title":"other","efforts":["medium"]}]).to_string())
    .execute(&env.pool)
    .await?;
    // B — единственный объявленный готовый профиль, а старой модели нет в каталоге.
    apply_declarations(
        &env.pool,
        env.owner(),
        env.machine(),
        CONNECTION,
        &[ACC_B],
        &["opencode"],
        &[MODEL_PAID],
    )
    .await?;
    let result = preview(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(result.chosen_account(), Some(ACC_B));
    let decision = result.decision.expect("decision");
    assert_eq!(decision.model, MODEL_PAID);
    Ok(())
}

async fn assert_exact_named_placement_end_to_end(
    env: &Env,
    context: &NamedValidationContext,
    account: &str,
    harness: &str,
) -> TestResult {
    env.set_policy(vec![candidate(harness, MODEL_PAID)]).await?;
    let placed = place(
        env,
        context,
        &[AccountIntent::Explicit(account.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(placed.choice.account, account);
    assert_eq!(placed.choice.harness, harness);
    assert_eq!(placed.choice.model, MODEL_PAID);
    assert_eq!(placed.choice.pricing, crate::go_named::GoPricing::Paid);
    let execution = placed.created.execution.as_ref().expect("execution");
    assert_eq!(assignment_count(&env.pool, env.owner(), account).await?, 1);
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    let start_row = command_row(&env.pool, execution.command_id).await?;
    assert_eq!(start_row.kind, "go_start");
    assert_eq!(
        start_row.payload["go_binding"],
        placed.choice.binding_json()
    );
    let start_claim = outbox::claim_for_send_for_named_context(
        &env.pool,
        &start_row,
        &capabilities,
        context.clone(),
    )
    .await?
    .expect("go_start claim");
    assert_eq!(start_claim.row.id, execution.command_id);
    activate_execution(env, execution.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(execution.command_id)
    .execute(&env.pool)
    .await?;
    let dispatched = dispatch(env, context, placed.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, .. }
            if command_id == placed.submitted.command_id
    ));
    let input_row = command_row(&env.pool, placed.submitted.command_id).await?;
    assert_eq!(input_row.kind, "go_input");
    assert_eq!(
        input_row.payload["go_binding"],
        placed.choice.binding_json()
    );
    let input_claim = outbox::claim_for_send_for_named_context(
        &env.pool,
        &input_row,
        &capabilities,
        context.clone(),
    )
    .await?
    .expect("go_input claim");
    assert_eq!(input_claim.row.kind, "go_input");
    let mut conn = env.pool.acquire().await?;
    for command_id in [execution.command_id, placed.submitted.command_id] {
        let binding = crate::go_named::command_binding_in_tx(&mut conn, command_id)
            .await?
            .expect("command binding");
        assert_eq!(binding.account, account);
        assert_eq!(binding.harness, harness);
        assert_eq!(binding.profile_id, profile_for(account));
        assert_eq!(binding.model, MODEL_PAID);
        assert_eq!(binding.pricing, "paid");
    }
    let (chat_account, chat_harness, chat_profile): (String, String, Uuid) = sqlx::query_as(
        "select account, harness, profile_id from go_chat_bindings where conversation_id=$1",
    )
    .bind(placed.created.conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(chat_account, account);
    assert_eq!(chat_harness, harness);
    assert_eq!(chat_profile, profile_for(account));
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments where owner_id=$1 and conversation_id=$2",
    )
    .bind(env.owner())
    .bind(placed.created.conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(rows, 1);
    assert_eq!(assignment_count(&env.pool, env.owner(), account).await?, 1);
    assert_eq!(
        workload(&env.pool, env.owner(), account).await?.active_paid,
        1
    );
    Ok(())
}

#[tokio::test]
async fn pi_only_placement_ignores_ambient_legacy_catalog_without_model() -> TestResult {
    let env = setup(&[ACC_B], &["pi"], &[MODEL_PAID], &[]).await?;
    sqlx::query(
        "update machine_harnesses
            set models=$2::jsonb,
                auth_required='[{\"provider\":\"opencode-go\",\"reason\":\"logged_out\"}]'::jsonb
          where machine_id=$1 and harness='pi'",
    )
    .bind(env.machine())
    .bind(
        json!([{"id":"opencode-go/some-other-model","title":"other","efforts":["medium"]}])
            .to_string(),
    )
    .execute(&env.pool)
    .await?;
    assert_exact_named_placement_end_to_end(&env, &ctx(), ACC_B, "pi").await
}

#[tokio::test]
async fn pi_only_placement_ignores_ambient_legacy_auth_required() -> TestResult {
    let env = setup(&[ACC_B], &["pi"], &[MODEL_PAID], &[]).await?;
    sqlx::query(
        "update machine_harnesses
            set auth_required='[{\"provider\":\"opencode-go\",\"reason\":\"logged_out\"}]'::jsonb
          where machine_id=$1 and harness='pi'",
    )
    .bind(env.machine())
    .execute(&env.pool)
    .await?;
    assert_exact_named_placement_end_to_end(&env, &ctx(), ACC_B, "pi").await
}

#[tokio::test]
async fn opencode_placement_ignores_ambient_legacy_catalog_without_model() -> TestResult {
    let env = setup(&[ACC_B], &["opencode"], &[MODEL_PAID], &[]).await?;
    sqlx::query(
        "update machine_harnesses
            set models=$2::jsonb,
                auth_required='[{\"provider\":\"opencode-go\",\"reason\":\"logged_out\"}]'::jsonb
          where machine_id=$1 and harness='opencode'",
    )
    .bind(env.machine())
    .bind(
        json!([{"id":"opencode-go/some-other-model","title":"other","efforts":["medium"]}])
            .to_string(),
    )
    .execute(&env.pool)
    .await?;
    assert_exact_named_placement_end_to_end(&env, &ctx(), ACC_B, "opencode").await
}

#[tokio::test]
async fn opencode_placement_ignores_ambient_legacy_auth_required() -> TestResult {
    let env = setup(&[ACC_B], &["opencode"], &[MODEL_PAID], &[]).await?;
    sqlx::query(
        "update machine_harnesses
            set auth_required='[{\"provider\":\"opencode-go\",\"reason\":\"logged_out\"}]'::jsonb
          where machine_id=$1 and harness='opencode'",
    )
    .bind(env.machine())
    .execute(&env.pool)
    .await?;
    assert_exact_named_placement_end_to_end(&env, &ctx(), ACC_B, "opencode").await
}

#[tokio::test]
async fn named_profile_without_ambient_catalog_entry_keeps_exact_model() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    sqlx::query(
        "update machine_harnesses set models='[]'::jsonb, auth_required='[]'::jsonb
          where machine_id=$1 and harness='opencode'",
    )
    .bind(env.machine())
    .execute(&env.pool)
    .await?;
    let result = preview(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(result.chosen_account(), Some(ACC_A));
    assert_eq!(result.decision.expect("decision").model, MODEL_PAID);
    Ok(())
}

#[tokio::test]
async fn approval_cannot_cross_requester_or_be_reused_for_continuation() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let choice = env
        .choice_for(
            ACC_A,
            "opencode",
            MODEL_PAID,
            crate::go_named::GoPricing::Paid,
        )
        .await?;
    let approval = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let approval = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            &ExplicitApprovalRequest {
                requester_conversation_id: env.seed.conversation_id,
                operation_key: "continue-approval-1".to_owned(),
                target_conversation_id: None,
            },
            &choice,
            Utc::now(),
        )
        .await?;
        let granted = go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            approval.approval_id,
            true,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        granted
    };
    // Цель None одобрена для нового чата, а не для продолжения существующего.
    let continuation = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &choice,
        Actor::Delegate {
            can_request_approval: true,
        },
        &AccountIntent::Explicit(ACC_A.to_owned()),
        Some(ExplicitApprovalUse {
            approval_id: approval.approval_id,
            requester_conversation_id: env.seed.conversation_id,
            operation_key: "continue-approval-1".to_owned(),
        }),
    )
    .await;
    assert!(
        continuation.is_err(),
        "new-chat approval must not authorize continuation"
    );
    Ok(())
}

#[tokio::test]
async fn continuation_rejects_explicit_account_that_differs_from_choice() -> TestResult {
    let env = setup(&[ACC_A, ACC_B], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let submitted = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        Actor::Owner,
        &AccountIntent::Explicit(ACC_B.to_owned()),
        None,
    )
    .await;
    assert!(
        submitted.is_err(),
        "explicit continuation account B must not be accepted for choice A"
    );
    Ok(())
}

#[tokio::test]
async fn named_selection_uses_fresh_db_time_after_locks_not_caller_now() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    env.save_permissions(ACC_A, true, false).await?;
    let real_now = Utc::now();
    sqlx::query(
        "update go_usage_snapshots
            set rolling_resets_at=$3, weekly_resets_at=$3, monthly_resets_at=$3
          where owner_id=$1 and account=$2",
    )
    .bind(env.owner())
    .bind(ACC_A)
    .bind(real_now - ChronoDuration::seconds(1))
    .execute(&env.pool)
    .await?;
    let stale_caller_now = real_now - ChronoDuration::seconds(30);
    let result = preview_at(
        &env,
        &ctx(),
        &[AccountIntent::Auto],
        Actor::Owner,
        stale_caller_now,
    )
    .await?;
    assert!(
        matches!(result.decision, Err(RouteError::NoExecutor { .. })),
        "expired snapshot must be rejected after lock wait even with old caller now"
    );
    Ok(())
}

#[tokio::test]
async fn parallel_capacity_is_per_exact_model_and_harness_not_whole_pair() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode", "pi"],
        &[MODEL_PAID, MODEL_ALT],
        &[(ACC_A, 20, 20, 20)],
    )
    .await?;
    env.set_policy(vec![
        candidate("pi", MODEL_PAID),
        candidate("opencode", MODEL_PAID),
    ])
    .await?;
    let context = ctx();
    let placed = place(
        &env,
        &context,
        &[
            AccountIntent::Explicit(ACC_A.to_owned()),
            AccountIntent::Absent,
        ],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(placed.choice.harness, "pi");
    // Несколько моделей на одном аккаунте: активный ход Pi на PAID не занимает слот ALT.
    let mut alt_policy = policy(vec![candidate("opencode", MODEL_ALT)]);
    alt_policy
        .max_parallel
        .insert(format!("opencode/{MODEL_ALT}"), 1);
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        routing::save_policy(&mut tx, env.owner(), Some(&alt_policy), None).await?;
        tx.commit().await?;
    }
    let alt = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(alt.chosen_account(), Some(ACC_A));
    // Та же модель на другом харнессе имеет собственный потолок.
    let mut opencode_policy = policy(vec![candidate("opencode", MODEL_PAID)]);
    opencode_policy
        .max_parallel
        .insert(format!("opencode/{MODEL_PAID}"), 1);
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        routing::save_policy(&mut tx, env.owner(), Some(&opencode_policy), None).await?;
        tx.commit().await?;
    }
    let opencode = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert_eq!(opencode.chosen_account(), Some(ACC_A));
    Ok(())
}

#[tokio::test]
async fn approval_operation_requester_and_turn_are_exact_and_idempotent() -> TestResult {
    let env = setup(&[ACC_A, ACC_B], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let choice_a = env
        .choice_for(
            ACC_A,
            "opencode",
            MODEL_PAID,
            crate::go_named::GoPricing::Paid,
        )
        .await?;
    let choice_b = env
        .choice_for(
            ACC_B,
            "opencode",
            MODEL_PAID,
            crate::go_named::GoPricing::Paid,
        )
        .await?;
    let other = testkit::seed_conversation(&env.pool, env.owner(), env.machine()).await;
    sqlx::query("update conversations set memory_domain=null where owner_id=$1")
        .bind(env.owner())
        .execute(&env.pool)
        .await?;
    let request = ExplicitApprovalRequest {
        requester_conversation_id: env.seed.conversation_id,
        operation_key: "spawn-op-1".to_owned(),
        target_conversation_id: None,
    };
    let approval = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let first = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            &request,
            &choice_a,
            Utc::now(),
        )
        .await?;
        let retry = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            &request,
            &choice_a,
            Utc::now(),
        )
        .await?;
        assert_eq!(first.approval_id, retry.approval_id);
        assert!(matches!(
            go_policy::request_explicit_approval_in_tx(
                &mut tx,
                env.owner(),
                &request,
                &choice_b,
                Utc::now(),
            )
            .await,
            Err(go_policy::GoPolicyError::ApprovalConflict(
                "operation_conflict"
            ))
        ));
        let granted = go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            first.approval_id,
            true,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        granted
    };
    let delegate = Actor::Delegate {
        can_request_approval: true,
    };
    // Другой агент того же владельца не использует одобрение даже с тем же ключом операции.
    let mut other_template = template();
    other_template.parent = Some(crate::conversations::ParentLink {
        id: other,
        spawn_depth: 1,
    });
    let mut tx = crate::db::begin(&env.pool).await?;
    let wrong_use = place_new_chat_in_tx(
        &mut tx,
        PlaceGoChatRequest {
            query: route_query(&env, &[AccountIntent::Explicit(ACC_A.to_owned())], delegate),
            origin: NamedPolicyOrigin::NewChat,
            approval: Some(ExplicitApprovalUse {
                approval_id: approval.approval_id,
                requester_conversation_id: other,
                operation_key: "spawn-op-1".to_owned(),
            }),
            template: template(),
            initial: initial_input("wrong-requester"),
            limits: LimitsConfig::default(),
            registry: &Registry::new(HubTimers::default()),
            correlation_id: Uuid::now_v7(),
            context: &context,
        },
    )
    .await;
    tx.rollback().await?;
    assert!(wrong_use.is_err(), "cross-requester grant must fail");
    // Доверенный родитель не совпадает с просителем одобрения, даже если вызвавший назвал старый.
    let mut tx = crate::db::begin(&env.pool).await?;
    let wrong_parent = place_new_chat_in_tx(
        &mut tx,
        PlaceGoChatRequest {
            query: route_query(&env, &[AccountIntent::Explicit(ACC_A.to_owned())], delegate),
            origin: NamedPolicyOrigin::NewChat,
            approval: Some(ExplicitApprovalUse {
                approval_id: approval.approval_id,
                requester_conversation_id: env.seed.conversation_id,
                operation_key: "spawn-op-1".to_owned(),
            }),
            template: other_template,
            initial: initial_input("wrong-parent"),
            limits: LimitsConfig::default(),
            registry: &Registry::new(HubTimers::default()),
            correlation_id: Uuid::now_v7(),
            context: &context,
        },
    )
    .await;
    tx.rollback().await?;
    assert!(wrong_parent.is_err(), "parent requester mismatch must fail");

    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        delegate,
        NamedPolicyOrigin::NewChat,
        Some(ExplicitApprovalUse {
            approval_id: approval.approval_id,
            requester_conversation_id: env.seed.conversation_id,
            operation_key: "spawn-op-1".to_owned(),
        }),
    )
    .await?;
    let start_command = placed
        .created
        .execution
        .as_ref()
        .expect("started")
        .command_id;
    let mut conn = env.pool.acquire().await?;
    for command in [start_command, placed.submitted.command_id] {
        let turn = go_policy::load_command_turn_context_in_tx(&mut conn, command)
            .await?
            .expect("persisted command policy");
        assert!(
            context
                .authority
                .authorize_turn(
                    &mut conn,
                    placed.created.conversation_id,
                    &placed.choice,
                    Some(&turn)
                )
                .await
                .is_ok()
        );
    }
    // Другой ход с тем же одобрением отклоняется по consumed_turn/start.
    let execution_id = placed
        .created
        .execution
        .as_ref()
        .expect("execution")
        .execution_id;
    let fake = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state,dispatch_attempt)
         values($1,$2,$3,$4,1,'cancel_input','{}','completed',0)",
    )
    .bind(fake)
    .bind(env.machine())
    .bind(placed.created.conversation_id)
    .bind(execution_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "insert into go_command_policies(command_id,owner_id,conversation_id,actor,origin,intent,approval_id)
         values($1,$2,$3,'delegate','new_chat','explicit',$4)",
    )
    .bind(fake)
    .bind(env.owner())
    .bind(placed.created.conversation_id)
    .bind(approval.approval_id)
    .execute(&mut *conn)
    .await?;
    let fake_turn = go_policy::load_command_turn_context_in_tx(&mut conn, fake)
        .await?
        .expect("fake policy");
    assert!(matches!(
        context
            .authority
            .authorize_turn(
                &mut conn,
                placed.created.conversation_id,
                &placed.choice,
                Some(&fake_turn)
            )
            .await,
        Err(crate::go_named::NamedError::PolicyDenied(
            "approval_turn_mismatch"
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn real_continuation_derives_scope_for_policy_authority_and_none_denies() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let execution = placed.created.execution.as_ref().expect("execution");
    activate_execution(&env, execution.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(execution.command_id)
    .execute(&env.pool)
    .await?;
    let dispatched = dispatch(&env, &context, placed.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { .. }
    ));
    for receipt in [
        crate::delivery::receipts::InputReceipt::Stored,
        crate::delivery::receipts::InputReceipt::TransmissionStarted,
        crate::delivery::receipts::InputReceipt::Accepted,
    ] {
        crate::delivery::receipts::apply_input_receipt(
            &env.pool,
            placed.submitted.command_id,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    let wake_request = SubmitInput {
        owner_id: env.owner(),
        conversation_id: placed.created.conversation_id,
        idempotency_key: "wake-continuation-test".to_owned(),
        content: text("continue"),
        received_at: Utc::now(),
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let mut tx = crate::db::begin(&env.pool).await?;
    let denied = crate::go_named::submit_input_in_tx(
        &mut tx,
        &wake_request,
        &placed.choice,
        Utc::now(),
        &context,
    )
    .await;
    assert!(
        denied.is_err(),
        "turn=None must never authorize a continuation"
    );
    tx.rollback().await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let (choice, turn) = crate::go_named::continuation_choice_in_tx(
        &mut tx,
        env.owner(),
        placed.created.conversation_id,
        &context,
    )
    .await?;
    let turn = turn.expect("authorized prior command policy");
    let continuation_context = context.clone().with_turn(Some(turn));
    let submitted = crate::go_named::submit_input_in_tx(
        &mut tx,
        &wake_request,
        &choice,
        Utc::now(),
        &continuation_context,
    )
    .await?;
    tx.commit().await?;
    assert_eq!(submitted.state, crate::model::InputState::Queued);
    Ok(())
}

#[tokio::test]
async fn pre_send_cancel_and_denial_release_slot_but_uncertain_stays_counted() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let mut limited = policy(vec![candidate("opencode", MODEL_PAID)]);
    limited
        .max_parallel
        .insert(format!("opencode/{MODEL_PAID}"), 1);
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        routing::save_policy(&mut tx, env.owner(), Some(&limited), None).await?;
        tx.commit().await?;
    }
    let first = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        1
    );
    crate::delivery::control::cancel_input(
        &env.pool,
        env.owner(),
        first.submitted.input_id,
        "cancel-slot",
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        0
    );
    env.save_permissions(ACC_A, true, true).await?;
    let second = place(
        &env,
        &context,
        &[AccountIntent::Auto],
        Actor::Delegate {
            can_request_approval: false,
        },
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let exec = second.created.execution.as_ref().expect("execution");
    activate_execution(&env, exec.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    ).bind(exec.command_id).execute(&env.pool).await?;
    env.save_permissions(ACC_A, true, false).await?;
    let blocked = dispatch(&env, &context, second.created.conversation_id).await?;
    assert!(matches!(
        blocked,
        crate::delivery::dispatch::DispatchOutcome::Blocked(_)
    ));
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        0
    );
    let third = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let exec3 = third.created.execution.as_ref().expect("execution");
    activate_execution(&env, exec3.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    ).bind(exec3.command_id).execute(&env.pool).await?;
    let dispatched = dispatch(&env, &context, third.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { .. }
    ));
    for receipt in [
        crate::delivery::receipts::InputReceipt::Stored,
        crate::delivery::receipts::InputReceipt::TransmissionStarted,
        crate::delivery::receipts::InputReceipt::AcceptanceUndetermined,
    ] {
        crate::delivery::receipts::apply_input_receipt(
            &env.pool,
            third.submitted.command_id,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    let counted = workload(&env.pool, env.owner(), ACC_A).await?;
    assert_eq!(counted.active_paid, 1);
    assert_eq!(counted.uncertain_paid, 1);
    let blocked_by_slot = preview(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert!(matches!(
        blocked_by_slot.decision,
        Err(RouteError::NoExecutor { .. })
    ));
    Ok(())
}

async fn work_counts(pool: &PgPool, owner: Uuid) -> Result<(i64, i64, i64, i64, i64), sqlx::Error> {
    let conversations: i64 =
        sqlx::query_scalar("select count(*) from conversations where owner_id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await?;
    let commands: i64 = sqlx::query_scalar(
        "select count(*) from commands c join conversations v on v.id=c.conversation_id where v.owner_id=$1",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where owner_id=$1")
        .bind(owner)
        .fetch_one(pool)
        .await?;
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where owner_id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await?;
    let bindings: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where owner_id=$1")
            .bind(owner)
            .fetch_one(pool)
            .await?;
    Ok((conversations, commands, inputs, assignments, bindings))
}

async fn assert_failed_placement_leaves_no_work(
    env: &Env,
    context: &NamedValidationContext,
    intents: &[AccountIntent],
    actor: Actor,
    origin: NamedPolicyOrigin,
    approval: Option<ExplicitApprovalUse>,
) -> TestResult {
    let before = work_counts(&env.pool, env.owner()).await?;
    let result = place(env, context, intents, actor, origin, approval).await;
    assert!(result.is_err(), "placement must be refused");
    let after = work_counts(&env.pool, env.owner()).await?;
    assert_eq!(after, before, "failed placement must leave no work");
    Ok(())
}

#[tokio::test]
async fn named_explicit_unknown_effort_is_rejected_without_ambient_model_evidence() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    sqlx::query(
        "update machine_harnesses set models='[]'::jsonb where machine_id=$1 and harness='opencode'",
    )
    .bind(env.machine())
    .execute(&env.pool)
    .await?;
    let mut unknown = candidate("opencode", MODEL_PAID);
    unknown.effort = Some("impossible".into());
    env.set_policy(vec![unknown]).await?;
    let previewed = preview(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    )
    .await?;
    assert!(
        matches!(previewed.decision, Err(RouteError::NoExecutor { .. })),
        "unknown explicit effort must not pass without declared evidence"
    );
    assert_eq!(previewed.selected_choice, None);
    assert_failed_placement_leaves_no_work(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await
}

#[tokio::test]
async fn named_level_without_declared_evidence_uses_native_default_not_request_level() -> TestResult
{
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    sqlx::query(
        "update machine_harnesses set models='[]'::jsonb where machine_id=$1 and harness='opencode'",
    )
    .bind(env.machine())
    .execute(&env.pool)
    .await?;
    let mut without_effort = candidate("opencode", MODEL_PAID);
    without_effort.effort = None;
    env.set_policy(vec![without_effort]).await?;
    let mut query = route_query(
        &env,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    );
    query.request.level = Some("low".into());
    let mut tx = crate::db::begin(&env.pool).await?;
    let result = preview_go_route_in_tx(&mut tx, &query, &ctx()).await?;
    tx.rollback().await?;
    let decision = result.decision.expect("declared default effort");
    assert_eq!(decision.effort, "medium");
    let placed = place(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let effort: String = sqlx::query_scalar("select effort from conversations where id=$1")
        .bind(placed.created.conversation_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(effort, "medium");
    Ok(())
}

#[tokio::test]
async fn named_placement_a_failure_does_not_block_b_or_fall_back_to_owner() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20), (ACC_B, 20, 20, 20)],
    )
    .await?;
    fail_poll(
        &env.pool,
        env.owner(),
        env.machine(),
        ACC_A,
        GoUsagePollFailureCode::Unauthorized,
    )
    .await?;
    assert_failed_placement_leaves_no_work(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let placed = place(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(placed.choice.account, ACC_B);
    assert_eq!(placed.choice.harness, "opencode");
    assert_eq!(placed.choice.model, MODEL_PAID);
    Ok(())
}

#[tokio::test]
async fn named_stale_or_conflicting_b_fails_only_b_without_work() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20), (ACC_B, 20, 20, 20)],
    )
    .await?;
    sqlx::query(
        "update go_launch_declarations set catalog_state='stale'
          where machine_id=$1 and account=$2 and harness='opencode'",
    )
    .bind(env.machine())
    .bind(ACC_B)
    .execute(&env.pool)
    .await?;
    assert_failed_placement_leaves_no_work(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let a = place(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(a.choice.account, ACC_A);

    apply_declarations(
        &env.pool,
        env.owner(),
        env.machine(),
        CONNECTION,
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
    )
    .await?;
    let other_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other-machine')")
        .bind(other_machine)
        .bind(env.owner())
        .execute(&env.pool)
        .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         values($1,$2,$3,$4,'ready',$5,$6,$7)",
    )
    .bind(other_machine)
    .bind(ACC_B)
    .bind(profile_for(ACC_B))
    .bind(revision_for(ACC_B))
    .bind(1_i64)
    .bind(CONNECTION)
    .bind(RESTORE)
    .execute(&env.pool)
    .await?;
    assert_failed_placement_leaves_no_work(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    let a_again = place(
        &env,
        &ctx(),
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        None,
    )
    .await?;
    assert_eq!(a_again.choice.account, ACC_A);
    Ok(())
}

#[tokio::test]
async fn named_unauthorized_placements_leave_no_work() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let delegate = Actor::Delegate {
        can_request_approval: true,
    };
    for (actor, intents) in [
        (Actor::Owner, vec![AccountIntent::Auto]),
        (delegate, vec![AccountIntent::Explicit(ACC_A.to_owned())]),
        (delegate, vec![AccountIntent::Auto]),
    ] {
        assert_failed_placement_leaves_no_work(
            &env,
            &context,
            &intents,
            actor,
            NamedPolicyOrigin::NewChat,
            None,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_route_query_honors_schedule_rules_and_force_busy() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let mut limited = policy(vec![candidate("opencode", MODEL_PAID)]);
    limited
        .max_parallel
        .insert(format!("opencode/{MODEL_PAID}"), 2);
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        routing::save_policy(&mut tx, env.owner(), Some(&limited), None).await?;
        tx.commit().await?;
    }
    let context = ctx();
    let mut busy = route_query(
        &env,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    );
    busy.force_busy = vec![("opencode".to_owned(), MODEL_PAID.to_owned())];
    let mut tx = crate::db::begin(&env.pool).await?;
    let blocked = preview_go_route_in_tx(&mut tx, &busy, &context).await?;
    tx.rollback().await?;
    assert!(
        matches!(blocked.decision, Err(RouteError::NoExecutor { .. })),
        "force_busy must not be ignored by named route query"
    );
    let mut scheduled = route_query(
        &env,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    );
    scheduled.schedule_rules = Some(routing::ScheduleRules {
        danger_remaining_pct: 95.0,
        fresh_for: STALE,
    });
    let mut tx = crate::db::begin(&env.pool).await?;
    let red = preview_go_route_in_tx(&mut tx, &scheduled, &context).await?;
    tx.rollback().await?;
    assert!(
        matches!(red.decision, Err(RouteError::NoExecutor { .. })),
        "schedule window rules must not be ignored by named route query"
    );
    Ok(())
}

#[tokio::test]
async fn named_continuation_principal_comes_from_accepted_command_and_never_reuses_approval()
-> TestResult {
    let env = setup(&[ACC_A, ACC_B], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let choice_b = env
        .choice_for(
            ACC_B,
            "opencode",
            MODEL_PAID,
            crate::go_named::GoPricing::Paid,
        )
        .await?;
    let approval = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let approval = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            &ExplicitApprovalRequest {
                requester_conversation_id: env.seed.conversation_id,
                operation_key: "continuation-source-1".to_owned(),
                target_conversation_id: None,
            },
            &choice_b,
            Utc::now(),
        )
        .await?;
        let granted = go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            env.owner(),
            approval.approval_id,
            true,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        granted
    };
    let placed = place(
        &env,
        &context,
        &[AccountIntent::Explicit(ACC_B.to_owned())],
        Actor::Delegate {
            can_request_approval: true,
        },
        NamedPolicyOrigin::NewChat,
        Some(ExplicitApprovalUse {
            approval_id: approval.approval_id,
            requester_conversation_id: env.seed.conversation_id,
            operation_key: "continuation-source-1".to_owned(),
        }),
    )
    .await?;
    let execution = placed.created.execution.as_ref().expect("execution");
    activate_execution(&env, execution.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(execution.command_id)
    .execute(&env.pool)
    .await?;
    let dispatched = dispatch(&env, &context, placed.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { .. }
    ));
    for receipt in [
        crate::delivery::receipts::InputReceipt::Stored,
        crate::delivery::receipts::InputReceipt::TransmissionStarted,
        crate::delivery::receipts::InputReceipt::Accepted,
    ] {
        crate::delivery::receipts::apply_input_receipt(
            &env.pool,
            placed.submitted.command_id,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    let (choice, turn) = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let result = crate::go_named::continuation_choice_in_tx(
            &mut tx,
            env.owner(),
            placed.created.conversation_id,
            &context,
        )
        .await?;
        tx.commit().await?;
        result
    };
    let turn = turn.expect("accepted command policy");
    let mut conn = env.pool.acquire().await?;
    assert!(
        matches!(
            context
                .authority
                .authorize_turn(
                    &mut conn,
                    placed.created.conversation_id,
                    &choice,
                    Some(&turn)
                )
                .await,
            Err(crate::go_named::NamedError::PolicyDenied(
                "delegates_disabled"
            ))
        ),
        "earlier consumed approval must not authorize continuation"
    );
    let mut spoofed = turn.clone();
    spoofed.actor = crate::go_policy::NamedPolicyActor::Owner;
    assert!(
        matches!(
            context
                .authority
                .authorize_turn(
                    &mut conn,
                    placed.created.conversation_id,
                    &choice,
                    Some(&spoofed)
                )
                .await,
            Err(crate::go_named::NamedError::PolicyDenied(
                "continuation_policy_mismatch"
            ))
        ),
        "caller cannot replace accepted command principal"
    );
    env.save_permissions(ACC_B, false, true).await?;
    let mut start_as_source = turn.clone();
    start_as_source.accepted_command_id = Some(execution.command_id);
    assert!(
        matches!(
            context
                .authority
                .authorize_turn(
                    &mut conn,
                    placed.created.conversation_id,
                    &choice,
                    Some(&start_as_source)
                )
                .await,
            Err(crate::go_named::NamedError::PolicyDenied(
                "accepted_command_missing"
            ))
        ),
        "only an accepted input command can be the continuation principal"
    );
    assert!(
        context
            .authority
            .authorize_turn(
                &mut conn,
                placed.created.conversation_id,
                &choice,
                Some(&turn)
            )
            .await
            .is_ok()
    );
    let mut persisted_spoof = turn.clone();
    persisted_spoof.accepted_command_id = None;
    persisted_spoof.persisted_command_id = Some(placed.submitted.command_id);
    let spoof_context = context.clone().with_turn(Some(persisted_spoof));
    let spoof_request = SubmitInput {
        owner_id: env.owner(),
        conversation_id: placed.created.conversation_id,
        idempotency_key: "continuation-persisted-spoof".into(),
        content: text("spoof"),
        received_at: Utc::now(),
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let mut tx = crate::db::begin(&env.pool).await?;
    let spoofed_submit = crate::go_named::submit_input_in_tx(
        &mut tx,
        &spoof_request,
        &choice,
        Utc::now(),
        &spoof_context,
    )
    .await;
    tx.rollback().await?;
    assert!(
        matches!(
            spoofed_submit,
            Err(crate::go_named::NamedError::PolicyDenied(
                "persisted_command_not_allowed"
            ))
        ),
        "stored turn of another command cannot authorize a new operation"
    );
    let request = SubmitInput {
        owner_id: env.owner(),
        conversation_id: placed.created.conversation_id,
        idempotency_key: "continuation-no-reuse".into(),
        content: text("next"),
        received_at: Utc::now(),
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let continuation_context = context.clone().with_turn(Some(turn));
    let submitted = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let submitted = crate::go_named::submit_input_in_tx(
            &mut tx,
            &request,
            &choice,
            Utc::now(),
            &continuation_context,
        )
        .await?;
        tx.commit().await?;
        submitted
    };
    let policy: (String, String, Option<Uuid>) = sqlx::query_as(
        "select actor, intent, approval_id from go_command_policies where command_id=$1",
    )
    .bind(submitted.command_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(policy, ("delegate".into(), "explicit".into(), None));
    let approval_state: String =
        sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
            .bind(approval.approval_id)
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(approval_state, "consumed");
    Ok(())
}

#[derive(Clone, Copy)]
struct ScheduleProbe {
    hub_secs: i64,
    worker_secs: i64,
    rolling: u32,
    weekly: u32,
    reset_secs: i64,
    rolling_status: Option<&'static str>,
    weekly_status: Option<&'static str>,
}

async fn set_schedule_probe(env: &Env, account: &str, probe: ScheduleProbe) -> TestResult {
    let now = Utc::now();
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at=$3, worker_fetched_at=$4, hub_received_at=$5,
                rolling_percent=$6, weekly_percent=$7,
                rolling_status=coalesce($8::text, rolling_status),
                weekly_status=coalesce($9::text, weekly_status),
                rolling_resets_at=$10, weekly_resets_at=$11
          where owner_id=$1 and account=$2",
    )
    .bind(env.owner())
    .bind(account)
    .bind(now + ChronoDuration::seconds(probe.hub_secs))
    .bind(now + ChronoDuration::seconds(probe.worker_secs))
    .bind(now)
    .bind(probe.rolling as i32)
    .bind(probe.weekly as i32)
    .bind(probe.rolling_status)
    .bind(probe.weekly_status)
    .bind(now + ChronoDuration::seconds(probe.reset_secs))
    .bind(now + ChronoDuration::seconds(probe.reset_secs))
    .execute(&env.pool)
    .await?;
    Ok(())
}

async fn corrupt_schedule_snapshot_profile(env: &Env, account: &str) -> TestResult {
    sqlx::query(
        "update go_usage_snapshots set profile_id=$3
          where owner_id=$1 and account=$2",
    )
    .bind(env.owner())
    .bind(account)
    .bind(Uuid::now_v7())
    .execute(&env.pool)
    .await?;
    Ok(())
}

async fn preview_scheduled(
    env: &Env,
    context: &NamedValidationContext,
    query: &GoRouteQuery,
) -> Result<GoRoutePreview, GoAccountError> {
    let mut tx = crate::db::begin(&env.pool).await?;
    let result = preview_go_route_in_tx(&mut tx, query, context).await;
    tx.rollback().await?;
    result
}

async fn place_scheduled(
    env: &Env,
    context: &NamedValidationContext,
    query: &GoRouteQuery,
) -> Result<PlacedGoChat, Box<dyn std::error::Error + Send + Sync>> {
    let mut tx = crate::db::begin(&env.pool).await?;
    let registry = Registry::new(HubTimers::default());
    let initial = initial_input("schedule-place");
    let result = place_new_chat_in_tx(
        &mut tx,
        PlaceGoChatRequest {
            query: query.clone(),
            origin: NamedPolicyOrigin::NewChat,
            approval: None,
            template: template(),
            initial,
            limits: LimitsConfig::default(),
            registry: &registry,
            correlation_id: Uuid::now_v7(),
            context,
        },
    )
    .await;
    match result {
        Ok(placed) => {
            tx.commit().await?;
            Ok(placed)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(Box::new(error))
        }
    }
}

async fn schedule_free_auto_env() -> Result<Env, Box<dyn std::error::Error + Send + Sync>> {
    let env = setup(&[ACC_A, ACC_B], &["opencode"], &[MODEL_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    env.save_permissions(ACC_B, true, true).await?;
    Ok(env)
}

fn scheduled_query(env: &Env, intents: &[AccountIntent]) -> GoRouteQuery {
    let mut query = route_query(env, intents, Actor::Owner);
    query.schedule_rules = Some(routing::ScheduleRules {
        danger_remaining_pct: 20.0,
        fresh_for: STALE,
    });
    query
}

#[tokio::test]
async fn schedule_mixed_ab_preview_and_place_use_authoritative_hub_clock() -> TestResult {
    let env = schedule_free_auto_env().await?;
    let context = ctx();
    let query = scheduled_query(&env, &[AccountIntent::Auto]);

    // A: красное окно по времени хаба, хотя выборка воркера старая. B зелёный.
    set_schedule_probe(
        &env,
        ACC_A,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -2 * 24 * 3600,
            rolling: 90,
            weekly: 90,
            reset_secs: 3600,
            rolling_status: None,
            weekly_status: None,
        },
    )
    .await?;
    set_schedule_probe(
        &env,
        ACC_B,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -60,
            rolling: 5,
            weekly: 5,
            reset_secs: 3600,
            rolling_status: None,
            weekly_status: None,
        },
    )
    .await?;
    let preview = preview_scheduled(&env, &context, &query).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_B));
    assert!(preview.decision.is_ok(), "{:?}", preview.decision);
    let placed = place_scheduled(&env, &context, &query).await?;
    assert_eq!(placed.choice.account, ACC_B);

    // A: старт опроса по часам хаба устарел, хотя выборка воркера свежая:
    // окно не красно, Авто снова выбирает A по стабильному имени.
    set_schedule_probe(
        &env,
        ACC_A,
        ScheduleProbe {
            hub_secs: -2 * 3600,
            worker_secs: -60,
            rolling: 90,
            weekly: 90,
            reset_secs: 3600,
            rolling_status: None,
            weekly_status: None,
        },
    )
    .await?;
    let preview = preview_scheduled(&env, &context, &query).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_A));
    let placed = place_scheduled(&env, &context, &query).await?;
    assert_eq!(placed.choice.account, ACC_A);
    Ok(())
}

#[tokio::test]
async fn schedule_rate_limited_reset_and_source_rules_match_shared_window_facts() -> TestResult {
    let env = schedule_free_auto_env().await?;
    let context = ctx();
    let query = scheduled_query(&env, &[AccountIntent::Auto]);
    set_schedule_probe(
        &env,
        ACC_B,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -60,
            rolling: 5,
            weekly: 5,
            reset_secs: 3600,
            rolling_status: None,
            weekly_status: None,
        },
    )
    .await?;

    // Низкий процент с rate_limited по одному окну отображается как красное
    // окно: Авто выбирает разрешённый B, а не A по имени.
    set_schedule_probe(
        &env,
        ACC_A,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -60,
            rolling: 5,
            weekly: 5,
            reset_secs: 3600,
            rolling_status: Some("rate_limited"),
            weekly_status: None,
        },
    )
    .await?;
    let preview = preview_scheduled(&env, &context, &query).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_B));
    let placed = place_scheduled(&env, &context, &query).await?;
    assert_eq!(placed.choice.account, ACC_B);

    // Срок сброса rate_limited окна уже прошёл: окно не учитывается, A снова
    // разрешён и выбирается по имени.
    set_schedule_probe(
        &env,
        ACC_A,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -60,
            rolling: 5,
            weekly: 5,
            reset_secs: -60,
            rolling_status: Some("rate_limited"),
            weekly_status: None,
        },
    )
    .await?;
    let preview = preview_scheduled(&env, &context, &query).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_A));
    let placed = place_scheduled(&env, &context, &query).await?;
    assert_eq!(placed.choice.account, ACC_A);

    // Снимок не от текущего источника не считается доверенным для окон:
    // красный процент из чужого профиля не блокирует A в предвыборе и размещении.
    set_schedule_probe(
        &env,
        ACC_A,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -60,
            rolling: 90,
            weekly: 90,
            reset_secs: 3600,
            rolling_status: None,
            weekly_status: None,
        },
    )
    .await?;
    corrupt_schedule_snapshot_profile(&env, ACC_A).await?;
    let preview = preview_scheduled(&env, &context, &query).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_A));
    let placed = place_scheduled(&env, &context, &query).await?;
    assert_eq!(placed.choice.account, ACC_A);
    Ok(())
}

#[tokio::test]
async fn schedule_rules_keep_pinned_explicit_and_ordinary_selection() -> TestResult {
    let env = schedule_free_auto_env().await?;
    let context = ctx();
    set_schedule_probe(
        &env,
        ACC_A,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -2 * 24 * 3600,
            rolling: 90,
            weekly: 90,
            reset_secs: 3600,
            rolling_status: None,
            weekly_status: None,
        },
    )
    .await?;
    set_schedule_probe(
        &env,
        ACC_B,
        ScheduleProbe {
            hub_secs: -60,
            worker_secs: -60,
            rolling: 5,
            weekly: 5,
            reset_secs: 3600,
            rolling_status: None,
            weekly_status: None,
        },
    )
    .await?;
    let explicit = scheduled_query(&env, &[AccountIntent::Explicit(ACC_A.to_owned())]);
    let preview = preview_scheduled(&env, &context, &explicit).await?;
    assert!(
        matches!(preview.decision, Err(RouteError::NoExecutor { .. })),
        "explicit red A must fail closed, not fallback to B: {:?}",
        preview.decision
    );
    assert!(preview.selected_choice.is_none());
    assert!(place_scheduled(&env, &context, &explicit).await.is_err());

    // Без правил расписания обычные пороги маршрута не изменились.
    let ordinary = route_query(
        &env,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    );
    let preview = preview_scheduled(&env, &context, &ordinary).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_A));
    Ok(())
}

#[tokio::test]
async fn schedule_preview_preserves_outer_transaction_and_leaves_no_changes() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    let context = ctx();
    let before_revision: i64 =
        sqlx::query_scalar("select spawn_whitelist_revision from owners where id=$1")
            .bind(env.owner())
            .fetch_one(&env.pool)
            .await?;
    let before_conversations: i64 =
        sqlx::query_scalar("select count(*) from conversations where owner_id=$1")
            .bind(env.owner())
            .fetch_one(&env.pool)
            .await?;
    let before_bindings: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where owner_id=$1")
            .bind(env.owner())
            .fetch_one(&env.pool)
            .await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let changed: i64 = sqlx::query_scalar(
        "update owners set spawn_whitelist_revision=spawn_whitelist_revision+1
          where id=$1 returning spawn_whitelist_revision",
    )
    .bind(env.owner())
    .fetch_one(&mut *tx)
    .await?;
    let query = route_query(
        &env,
        &[AccountIntent::Explicit(ACC_A.to_owned())],
        Actor::Owner,
    );
    let preview = preview_go_route_in_tx(&mut tx, &query, &context).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_A));
    let inside: i64 = sqlx::query_scalar("select spawn_whitelist_revision from owners where id=$1")
        .bind(env.owner())
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(
        inside, changed,
        "outer write must survive successful preview"
    );
    let mut bad = query.clone();
    bad.request.task_type = "missing_task".into();
    let bad_preview = preview_go_route_in_tx(&mut tx, &bad, &context).await?;
    assert!(
        matches!(bad_preview.decision, Err(RouteError::UnknownTask { .. })),
        "failed preview must report its error",
    );
    let still_inside: i64 =
        sqlx::query_scalar("select spawn_whitelist_revision from owners where id=$1")
            .bind(env.owner())
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(
        still_inside, changed,
        "outer tx must stay usable after failure"
    );
    let inside_conversations: i64 =
        sqlx::query_scalar("select count(*) from conversations where owner_id=$1")
            .bind(env.owner())
            .fetch_one(&mut *tx)
            .await?;
    let inside_bindings: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where owner_id=$1")
            .bind(env.owner())
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(inside_conversations, before_conversations);
    assert_eq!(inside_bindings, before_bindings);
    tx.rollback().await?;
    let after_revision: i64 =
        sqlx::query_scalar("select spawn_whitelist_revision from owners where id=$1")
            .bind(env.owner())
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(after_revision, before_revision);
    let after_conversations: i64 =
        sqlx::query_scalar("select count(*) from conversations where owner_id=$1")
            .bind(env.owner())
            .fetch_one(&env.pool)
            .await?;
    let after_bindings: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where owner_id=$1")
            .bind(env.owner())
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(after_conversations, before_conversations);
    assert_eq!(after_bindings, before_bindings);
    Ok(())
}

#[tokio::test]
async fn direct_named_preview_spawn_read_and_replay_use_registry_authority() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20)],
    )
    .await?;
    env.save_permissions(ACC_A, false, true).await?;
    let owner = env.owner();
    let machine = env.machine();
    let mut overrides = BTreeMap::new();
    overrides.insert(
        MODEL_PAID.to_owned(),
        PriceConfig {
            input: 0.0,
            output: 0.0,
            cache_read: Some(0.0),
            cache_write: None,
        },
    );
    let authority = Arc::new(PolicyNamedAuthority::new(PriceBook::with_overrides(
        &overrides,
    )));
    let registry = Registry::new(HubTimers::default()).with_named_authority(authority);
    let _session = testkit::fake_session(
        &registry,
        machine,
        &[
            "pilot_v1",
            "instructions_v1",
            "session_tools_v1",
            "go_execution_v1",
        ],
        true,
    );
    let connection = registry
        .connection_id(machine)
        .ok_or("missing connection")?;
    apply_declarations(
        &env.pool,
        owner,
        machine,
        connection,
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
    )
    .await?;
    sqlx::query("update go_usage_snapshots set connection_id=$2 where owner_id=$1")
        .bind(owner)
        .bind(connection)
        .execute(&env.pool)
        .await?;
    sqlx::query(
        "update machines set availability='available',limits_ok=true,allowed_roots=$2::jsonb where id=$1",
    )
    .bind(machine)
    .bind(json!(["/tmp"]).to_string())
    .execute(&env.pool)
    .await?;
    sqlx::query("update machine_harnesses set models='[]'::jsonb where machine_id=$1 and harness='opencode'")
        .bind(machine)
        .execute(&env.pool)
        .await?;
    let parent = env.seed.conversation_id;
    sqlx::query(
        "update conversations set harness='opencode',model=$2,effort='medium',
                permission_mode='bypass',workdir='/tmp/w',memory_domain='personal',
                parent_conversation_id=null,spawn_depth=0 where id=$1",
    )
    .bind(parent)
    .bind(MODEL_PAID)
    .execute(&env.pool)
    .await?;
    let started_execution =
        crate::executions::start(&env.pool, owner, parent, Uuid::now_v7()).await?;
    sqlx::query(
        "update machine_harnesses
            set auth_required='[{\"provider\":\"opencode-go\",\"reason\":\"logged_out\"}]'::jsonb
          where machine_id=$1 and harness='opencode'",
    )
    .bind(machine)
    .execute(&env.pool)
    .await?;
    let context = crate::session_tools::ToolContext {
        memory: Default::default(),
        pool: env.pool.clone(),
        config: Arc::new(crate::config::SessionToolsConfig::default()),
        limits: Arc::new(LimitsConfig::default()),
        settle: crate::session_tools::settle::SettleConfig {
            idle_quiet: Duration::from_secs(5),
            idle_background_max: Duration::from_secs(15 * 60),
            nudge_enabled: true,
        },
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: Duration::from_secs(1800),
        routing_queue_horizon: Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: registry.clone(),
        shutdown: tokio_util::sync::CancellationToken::new(),
    };
    let call_id = Uuid::now_v7();
    let caller = crate::session_tools::Caller {
        owner_id: owner,
        conversation_id: parent,
        execution_id: started_execution.execution_id,
        machine_id: machine,
        call_id,
    };
    let preview = crate::session_tools::call(
        &context,
        &caller,
        "routing.preview",
        json!({
            "harness": "opencode",
            "model": MODEL_PAID,
            "go_intent": {"kind": "explicit", "account": ACC_A}
        }),
    )
    .await
    .map_err(|error| format!("preview: {error:?}"))?;
    assert_eq!(preview["decision"]["model"], MODEL_PAID, "{preview}");
    assert_eq!(preview["go"]["selected"]["account"], ACC_A, "{preview}");
    assert_eq!(preview["go"]["selected"]["pricing"], "free", "{preview}");
    assert_eq!(
        preview["go"]["candidates"][0]["accounts"][0]["account"],
        ACC_A
    );

    let spawned = crate::session_tools::call(
        &context,
        &caller,
        "sessions.spawn",
        json!({
            "harness": "opencode",
            "model": MODEL_PAID,
            "go_intent": {"kind": "explicit", "account": ACC_A},
            "brief": "synthetic direct named task"
        }),
    )
    .await
    .map_err(|error| format!("spawn: {error:?}"))?;
    assert_eq!(spawned["status"], "started", "{spawned}");
    assert_eq!(spawned["go_account"], ACC_A, "{spawned}");
    assert_eq!(spawned["go_confirmed"], false, "{spawned}");
    let child: Uuid = serde_json::from_value(spawned["session_id"].clone())?;
    let (account, harness, pricing): (String, String, String) = sqlx::query_as(
        "select b.account,b.harness,c.pricing from go_chat_bindings b
           join go_command_bindings c on c.conversation_id=b.conversation_id
          where b.conversation_id=$1 limit 1",
    )
    .bind(child)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(
        (account.as_str(), harness.as_str(), pricing.as_str()),
        (ACC_A, "opencode", "free")
    );
    let inspect = crate::session_tools::call(
        &context,
        &caller,
        "sessions.inspect",
        json!({"session_id": child, "messages": 0}),
    )
    .await
    .map_err(|error| format!("inspect: {error:?}"))?;
    assert_eq!(inspect["session"]["go_account"], ACC_A, "{inspect}");
    assert_eq!(inspect["session"]["go_confirmed"], false, "{inspect}");

    let replay = crate::session_tools::call(
        &context,
        &caller,
        "sessions.spawn",
        json!({
            "harness": "opencode",
            "model": MODEL_PAID,
            "go_intent": {"kind": "explicit", "account": ACC_A},
            "brief": "synthetic direct named task"
        }),
    )
    .await
    .map_err(|error| format!("replay: {error:?}"))?;
    assert_eq!(replay["status"], "started", "{replay}");
    assert_eq!(replay["session_id"], json!(child), "{replay}");
    assert_eq!(replay["go_account"], ACC_A, "{replay}");
    let children: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(parent)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(children, 1, "replay must not assign a second session");
    let conflicting = crate::session_tools::call(
        &context,
        &caller,
        "sessions.spawn",
        json!({
            "harness": "opencode",
            "model": MODEL_PAID,
            "go_intent": {"kind": "auto"},
            "brief": "synthetic direct named task"
        }),
    )
    .await;
    let conflict_error = conflicting.err().ok_or("conflicting replay must fail")?;
    assert_eq!(
        conflict_error.code,
        crate::session_tools::ToolErrorCode::InvalidArguments,
        "{}",
        conflict_error.message
    );
    let still_one: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(parent)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(still_one, 1);

    let (execution_id, start_command): (Uuid, Uuid) = sqlx::query_as(
        "select eb.execution_id, cmd.id
           from go_execution_bindings eb
           join commands cmd on cmd.conversation_id=eb.conversation_id
             and cmd.execution_id=eb.execution_id
             and cmd.execution_generation=eb.execution_generation
             and cmd.kind='go_start'
          where eb.conversation_id=$1
          order by cmd.created_at desc limit 1",
    )
    .bind(child)
    .fetch_one(&env.pool)
    .await?;
    activate_execution(&env, execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', result='{\"started\":true}'::jsonb where id=$1",
    )
    .bind(start_command)
    .execute(&env.pool)
    .await?;
    let confirmed = crate::session_tools::call(
        &context,
        &caller,
        "sessions.inspect",
        json!({"session_id": child, "messages": 0}),
    )
    .await
    .map_err(|error| format!("{error:?}"))?;
    assert_eq!(confirmed["session"]["go_confirmed"], true, "{confirmed}");
    sqlx::query("update commands set result='{\"started\":false}'::jsonb where id=$1")
        .bind(start_command)
        .execute(&env.pool)
        .await?;
    let rejected = crate::session_tools::call(
        &context,
        &caller,
        "sessions.inspect",
        json!({"session_id": child, "messages": 0}),
    )
    .await
    .map_err(|error| format!("{error:?}"))?;
    assert_eq!(rejected["session"]["go_confirmed"], false, "{rejected}");
    sqlx::query("update commands set result='{\"started\":true}'::jsonb where id=$1")
        .bind(start_command)
        .execute(&env.pool)
        .await?;
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(execution_id)
        .execute(&env.pool)
        .await?;
    let stopped = crate::session_tools::call(
        &context,
        &caller,
        "sessions.inspect",
        json!({"session_id": child, "messages": 0}),
    )
    .await
    .map_err(|error| format!("{error:?}"))?;
    assert_eq!(stopped["session"]["go_confirmed"], false, "{stopped}");

    let no_capability = Registry::new(HubTimers::default());
    let _no_capability_session = testkit::fake_session(
        &no_capability,
        machine,
        &["pilot_v1", "instructions_v1", "session_tools_v1"],
        true,
    );
    let mut no_capability_context = context.clone();
    no_capability_context.registry = no_capability;
    let no_capability_caller = crate::session_tools::Caller {
        call_id: Uuid::now_v7(),
        ..caller
    };
    let refused = crate::session_tools::call(
        &no_capability_context,
        &no_capability_caller,
        "sessions.spawn",
        json!({
            "harness": "opencode",
            "model": MODEL_PAID,
            "go_intent": {"kind": "auto"},
            "brief": "must refuse without go execution capability"
        }),
    )
    .await;
    let error = refused.err().ok_or("missing capability refusal")?;
    assert_eq!(
        error.code,
        crate::session_tools::ToolErrorCode::CapabilityMissing,
        "{}",
        error.message
    );

    Ok(())
}

#[tokio::test]
async fn pinned_auto_placement_recomputes_evidence_and_refuses_approval() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_PAID], &[]).await?;
    env.save_permissions(ACC_A, true, true).await?;
    let owner = env.owner();
    let machine = env.machine();
    let registry = Registry::new(HubTimers::default());
    let _session = testkit::fake_session(
        &registry,
        machine,
        &[
            "pilot_v1",
            "instructions_v1",
            "session_tools_v1",
            "go_execution_v1",
        ],
        true,
    );
    let connection = registry
        .connection_id(machine)
        .ok_or("missing connection")?;
    apply_declarations(
        &env.pool,
        owner,
        machine,
        connection,
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
    )
    .await?;
    sqlx::query("update go_usage_snapshots set connection_id=$2 where owner_id=$1")
        .bind(owner)
        .bind(connection)
        .execute(&env.pool)
        .await?;
    let context = ctx_on(connection, price_book(), STALE);
    let preview = preview(&env, &context, &[AccountIntent::Auto], Actor::Owner).await?;
    let choice = preview.selected_choice.clone().ok_or("no auto choice")?;
    assert_eq!(choice.account, ACC_A);

    let mut tx = crate::db::begin(&env.pool).await?;
    let placed = place_pinned_chat_in_tx(
        &mut tx,
        PlacePinnedGoChatRequest {
            owner_id: owner,
            machine_id: machine,
            choice: choice.clone(),
            intent: AccountIntent::Auto,
            basis: SelectionBasis::Explicit,
            effort: "medium".into(),
            actor: Actor::Owner,
            origin: NamedPolicyOrigin::NewChat,
            approval: None,
            template: template(),
            initial: initial_input("pinned-auto"),
            limits: LimitsConfig::default(),
            registry: &registry,
            correlation_id: Uuid::now_v7(),
            context: &context,
            turn_cost: 0,
            candidates: Vec::new(),
        },
    )
    .await?;
    tx.commit().await?;
    assert!(
        matches!(
            placed.basis,
            SelectionBasis::AutoPaid(_) | SelectionBasis::AutoFree { .. }
        ),
        "fresh auto basis must replace the caller's fake explicit value: {:?}",
        placed.basis
    );
    assert!(
        !placed.candidates.is_empty(),
        "fresh traces must not be empty"
    );
    assert_eq!(
        placed.candidates[0].selected_account.as_deref(),
        Some(ACC_A)
    );
    assert!(placed.turn_cost > 0);

    let mut tx = crate::db::begin(&env.pool).await?;
    let refused = place_pinned_chat_in_tx(
        &mut tx,
        PlacePinnedGoChatRequest {
            owner_id: owner,
            machine_id: machine,
            choice,
            intent: AccountIntent::Auto,
            basis: SelectionBasis::Explicit,
            effort: "medium".into(),
            actor: Actor::Delegate {
                can_request_approval: true,
            },
            origin: NamedPolicyOrigin::NewChat,
            approval: Some(ExplicitApprovalUse {
                approval_id: Uuid::now_v7(),
                requester_conversation_id: env.seed.conversation_id,
                operation_key: "pinned-auto-approval".into(),
            }),
            template: template(),
            initial: initial_input("pinned-auto-approval"),
            limits: LimitsConfig::default(),
            registry: &registry,
            correlation_id: Uuid::now_v7(),
            context: &context,
            turn_cost: 0,
            candidates: Vec::new(),
        },
    )
    .await;
    tx.rollback().await?;
    assert!(matches!(
        refused,
        Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(_)))
    ));
    Ok(())
}

#[tokio::test]
async fn testkit_real_startup_wires_priced_authority_into_registry_and_scheduler() -> TestResult {
    let pool = testkit::db().await;
    let pricing = BTreeMap::from([(
        MODEL_PAID.to_owned(),
        PriceConfig {
            input: 0.0,
            output: 0.0,
            cache_read: Some(0.0),
            cache_write: None,
        },
    )]);
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        testkit::TestHubOptions {
            http: Some(testkit::test_http_config()),
            pricing,
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let mut conn = pool.acquire().await?;
    assert_eq!(
        hub.registry
            .named_authority()
            .resolve_price(&mut conn, owner, MODEL_PAID)
            .await?,
        GoPricing::Free
    );
    assert_eq!(
        hub.app()
            .scheduler
            .named_authority()
            .resolve_price(&mut conn, owner, MODEL_PAID)
            .await?,
        GoPricing::Free
    );
    drop(conn);
    hub.shutdown.send(()).expect("stop test hub");
    hub.join.await??;
    Ok(())
}
