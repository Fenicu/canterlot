use super::*;
mod historical_paid_wake;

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
use crate::delivery::receipts::{InputReceipt, apply_input_receipt, apply_run_finished};
use crate::delivery::submit::SubmitInput;
use crate::go_declarations::{self, DeclarationOutcome};
use crate::go_named::{GoPricing, NamedValidationContext};
use crate::go_policy::{self, NamedPolicyOrigin, PolicyNamedAuthority};
use crate::go_usage::{
    self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
    RecordedPollReply,
};
use crate::model::ExecutionState;
use crate::outbox;
use crate::pricing::PriceBook;
use crate::session::Registry;
use crate::session_tools::go_selection::{AccountIntent, Actor};
use crate::session_tools::routing::{
    self, Candidate, Policy, ProviderThresholds, RouteRequest, TaskType,
};
use crate::testkit::{self, Seed};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const TASK: &str = "go_review_482_task";
const CONNECTION: Uuid = Uuid::from_u128(0x4820_0000_0000_7000_8000_0000_0000_0001);
const RESTORE: Uuid = Uuid::from_u128(0x4820_0000_0000_7000_8000_0000_0000_0003);
const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/test-free-model";
const ACC_A: &str = "go-a";
const ACC_B: &str = "go-b";
const STALE: Duration = Duration::from_secs(300);

fn at(seconds: i64) -> DateTime<Utc> {
    Utc::now() - ChronoDuration::seconds(60) + ChronoDuration::seconds(seconds)
}

fn whole_micros(value: DateTime<Utc>) -> DateTime<Utc> {
    value - ChronoDuration::nanoseconds(i64::from(value.timestamp_subsec_nanos() % 1000))
}

fn profile_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4820_0000_0000_7000_8000_0000_0000_1011),
        ACC_B => Uuid::from_u128(0x4820_0000_0000_7000_8000_0000_0000_1012),
        other => panic!("unknown synthetic account {other}"),
    }
}

fn revision_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4820_0000_0000_7000_8000_0000_0000_2011),
        ACC_B => Uuid::from_u128(0x4820_0000_0000_7000_8000_0000_0000_2012),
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

fn ctx() -> NamedValidationContext {
    NamedValidationContext::with_authority(
        CONNECTION,
        RESTORE,
        STALE,
        Arc::new(PolicyNamedAuthority::new(price_book())),
    )
}

fn text(value: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text {
        text: value.to_owned(),
    }]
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

    async fn set_policy_with_threshold(
        &self,
        candidates: Vec<Candidate>,
        threshold: f64,
    ) -> TestResult {
        self.set_policy_with_threshold_and_minutes(candidates, threshold, 60)
            .await
    }

    async fn set_policy_with_threshold_and_minutes(
        &self,
        candidates: Vec<Candidate>,
        threshold: f64,
        expected_minutes: i64,
    ) -> TestResult {
        let mut policy = policy_with_threshold(candidates, threshold);
        if let Some(task) = policy.task_types.get_mut(TASK) {
            task.expected_minutes = expected_minutes;
        }
        let mut tx = crate::db::begin(&self.pool).await?;
        routing::save_policy(&mut tx, self.owner(), Some(&policy), None).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn set_policy(&self, candidates: Vec<Candidate>) -> TestResult {
        self.set_policy_with_threshold(candidates, 100.0).await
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
    let connection = AuthenticatedConnection {
        machine_id: machine,
        connection_id: CONNECTION,
    };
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
            connection,
            restore_generation: RESTORE,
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

async fn setup(
    accounts: &[&'static str],
    harnesses: &[&'static str],
    models: &[&'static str],
    usage: &[(&str, u32, u32, u32)],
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
    for account in accounts {
        mark_named(&pool, seed.owner_id, seed.machine_id, account).await?;
    }
    for account in accounts {
        let (five, weekly, monthly) = usage
            .iter()
            .find(|(name, _, _, _)| *name == *account)
            .map(|(_, five, weekly, monthly)| (*five, *weekly, *monthly))
            .unwrap_or((20, 20, 20));
        publish_snapshot(
            &pool,
            seed.owner_id,
            seed.machine_id,
            account,
            five,
            weekly,
            monthly,
        )
        .await?;
    }
    let env = Env { pool, seed };
    env.set_policy(vec![candidate("opencode", MODEL_PAID)])
        .await?;
    Ok(env)
}

fn template_for(harness: &str) -> NewConversation {
    NewConversation {
        owner_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        harness: harness.into(),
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

async fn preview_for(
    env: &Env,
    context: &NamedValidationContext,
    intents: &[AccountIntent],
) -> Result<GoRoutePreview, GoAccountError> {
    let mut tx = crate::db::begin(&env.pool).await?;
    let query = route_query(env, intents, Actor::Owner);
    let result = preview_go_route_in_tx(&mut tx, &query, context).await;
    let _ = tx.rollback().await;
    result
}

async fn place_on(
    env: &Env,
    context: &NamedValidationContext,
    harness: &str,
    intents: &[AccountIntent],
) -> Result<PlacedGoChat, GoAccountError> {
    let mut tx = crate::db::begin(&env.pool).await?;
    let registry = Registry::new(HubTimers::default());
    let result = place_new_chat_in_tx(
        &mut tx,
        PlaceGoChatRequest {
            query: route_query(env, intents, Actor::Owner),
            origin: NamedPolicyOrigin::NewChat,
            approval: None,
            template: template_for(harness),
            initial: initial_input("place"),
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

fn gate() -> crate::delivery::dispatch::GateInputs {
    crate::delivery::dispatch::GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
    }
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

async fn release_claim(pool: &PgPool, command_id: Uuid) -> TestResult {
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(command_id)
        .execute(pool)
        .await?;
    Ok(())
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

async fn submit_continuation(
    env: &Env,
    context: &NamedValidationContext,
    conversation: Uuid,
    choice: &AuthorizedGoChoice,
    intent: &AccountIntent,
    key: &str,
    content: &str,
) -> Result<SubmittedInput, GoAccountError> {
    let mut tx = crate::db::begin(&env.pool).await?;
    let req = SubmitInput {
        owner_id: env.owner(),
        conversation_id: conversation,
        idempotency_key: key.to_owned(),
        content: text(content),
        received_at: Utc::now(),
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let result = submit_go_input_in_tx(
        &mut tx,
        SubmitGoInputRequest {
            input: req,
            choice,
            actor: Actor::Owner,
            origin: NamedPolicyOrigin::Continuation,
            intent: intent.clone(),
            approval: None,
            target_effort: None,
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

async fn placed_and_dispatched_free(
    env: &Env,
    context: &NamedValidationContext,
) -> Result<(PlacedGoChat, Uuid), Box<dyn std::error::Error + Send + Sync>> {
    let placed = place_on(env, context, "opencode", &[AccountIntent::Auto])
        .await
        .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    assert_eq!(placed.choice.pricing, GoPricing::Free);
    let exec = placed.created.execution.as_ref().expect("execution");
    activate_execution(env, exec.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(exec.command_id)
    .execute(&env.pool)
    .await?;
    let dispatched = dispatch(env, context, placed.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, .. }
            if command_id == placed.submitted.command_id
    ));
    let command_id = placed.submitted.command_id;
    Ok((placed, command_id))
}

#[tokio::test]
async fn auto_paid_continuation_refuses_m8_k5_with_one_unobserved_assignment() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 92, 92, 92)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    assert_eq!(placed.choice.account, ACC_A);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        1
    );

    let refused = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "m8-k5-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "M=8 with one unobserved turn and K=5 must refuse the paid Auto continuation: {refused:?}"
    );
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        1
    );
    Ok(())
}

#[tokio::test]
async fn auto_paid_continuation_counts_one_cross_harness_unobserved_turn() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode", "pi"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let opencode = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    crate::delivery::control::cancel_input(
        &env.pool,
        env.owner(),
        opencode.submitted.input_id,
        "clear-opencode-load",
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        0
    );

    env.set_policy(vec![candidate("pi", MODEL_PAID)]).await?;
    let pi = place_on(
        &env,
        &context,
        "pi",
        &[AccountIntent::Explicit(ACC_A.to_owned())],
    )
    .await?;
    assert_eq!(pi.choice.harness, "pi");
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        1
    );

    publish_snapshot(&env.pool, env.owner(), env.machine(), ACC_A, 92, 92, 92).await?;
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        1
    );

    let refused = submit_continuation(
        &env,
        &context,
        opencode.created.conversation_id,
        &opencode.choice,
        &AccountIntent::Auto,
        "cross-harness-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "one unobserved Pi turn must count for the OpenCode Auto continuation: {refused:?}"
    );
    assert_eq!(
        workload(&env.pool, env.owner(), ACC_A).await?.active_paid,
        1
    );
    Ok(())
}

#[tokio::test]
async fn auto_paid_continuation_positive_control_without_load_is_allowed() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 80, 80, 80)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    let submitted = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "positive-control-continuation",
        "next",
    )
    .await?;
    assert_eq!(submitted.state, crate::model::InputState::Queued);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 2);
    Ok(())
}

#[tokio::test]
async fn auto_paid_continuation_replay_returns_same_command_without_second_assignment() -> TestResult
{
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 80, 80, 80)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    let first = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "replay-auto-continuation",
        "same body",
    )
    .await?;
    publish_snapshot(&env.pool, env.owner(), env.machine(), ACC_A, 92, 92, 92).await?;
    let commands_before: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(placed.created.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    let replay = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "replay-auto-continuation",
        "same body",
    )
    .await?;
    assert_eq!(replay, first);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 2);
    let commands_after: i64 =
        sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
            .bind(placed.created.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(commands_after, commands_before);
    Ok(())
}

#[tokio::test]
async fn explicit_paid_continuation_ignores_k_buffer() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 92, 92, 92)],
    )
    .await?;
    let context = ctx();
    let placed = place_on(
        &env,
        &context,
        "opencode",
        &[AccountIntent::Explicit(ACC_A.to_owned())],
    )
    .await?;
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);
    let submitted = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Explicit(ACC_A.to_owned()),
        "explicit-ignores-k",
        "next",
    )
    .await?;
    assert_eq!(submitted.state, crate::model::InputState::Queued);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 2);
    Ok(())
}

#[tokio::test]
async fn explicit_paid_continuation_enforces_effective_policy_threshold() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20)],
    )
    .await?;
    let context = ctx();
    let placed = place_on(
        &env,
        &context,
        "opencode",
        &[AccountIntent::Explicit(ACC_A.to_owned())],
    )
    .await?;
    env.set_policy_with_threshold(vec![candidate("opencode", MODEL_PAID)], 50.0)
        .await?;
    publish_snapshot(&env.pool, env.owner(), env.machine(), ACC_A, 60, 60, 60).await?;
    let refused = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Explicit(ACC_A.to_owned()),
        "threshold-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "continuation must enforce the effective policy threshold: {refused:?}"
    );
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);
    Ok(())
}

#[tokio::test]
async fn paid_continuation_enforces_active_weekly_reserve() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20)],
    )
    .await?;
    let context = ctx();
    env.save_permissions(ACC_A, true, true).await?;
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_reserve_active)
         values('opencode',$1,true)
         on conflict(provider,account) do update set weekly_reserve_active=true",
    )
    .bind(ACC_A)
    .execute(&env.pool)
    .await?;
    let refused = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "reserve-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "continuation must enforce the active weekly reserve: {refused:?}"
    );
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);
    Ok(())
}

#[tokio::test]
async fn auto_paid_continuation_refuses_without_reselecting_better_pair() -> TestResult {
    let env = setup(
        &[ACC_A, ACC_B],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20), (ACC_B, 20, 20, 20)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    env.save_permissions(ACC_B, true, true).await?;
    let context = ctx();
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    assert_eq!(placed.choice.account, ACC_A);
    publish_snapshot(&env.pool, env.owner(), env.machine(), ACC_A, 92, 92, 92).await?;
    let refused = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "no-reselect-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "loaded Auto continuation must refuse rather than move: {refused:?}"
    );
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_B).await?, 0);
    let mut conn = env.pool.acquire().await?;
    let chat = crate::go_named::chat_binding_in_tx(&mut conn, placed.created.conversation_id)
        .await?
        .expect("chat binding");
    assert_eq!(chat.account, ACC_A);
    Ok(())
}

#[tokio::test]
async fn free_continuation_and_outbox_reject_auth_denial_and_recover() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let (placed, command_id) = placed_and_dispatched_free(&env, &context).await?;
    assert!(claim(&env, &context, command_id).await?);
    release_claim(&env.pool, command_id).await?;

    fail_poll(
        &env.pool,
        env.owner(),
        env.machine(),
        ACC_A,
        GoUsagePollFailureCode::Unauthorized,
    )
    .await?;
    assert!(
        !claim(&env, &context, command_id).await?,
        "outbox revalidation must refuse a free command after authoritative auth denial"
    );
    let refused = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-auth-refused",
        "next",
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "free continuation must refuse after authoritative auth denial: {refused:?}"
    );
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);

    publish_snapshot(&env.pool, env.owner(), env.machine(), ACC_A, 20, 20, 20).await?;
    assert!(
        claim(&env, &context, command_id).await?,
        "successful poll must recover outbox revalidation"
    );
    release_claim(&env.pool, command_id).await?;
    let recovered = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-auth-recovered",
        "next",
    )
    .await?;
    assert_eq!(recovered.state, crate::model::InputState::Queued);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 2);
    Ok(())
}

#[tokio::test]
async fn free_validation_preserves_exemption_for_transient_paid_failure() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let (placed, command_id) = placed_and_dispatched_free(&env, &context).await?;
    fail_poll(
        &env.pool,
        env.owner(),
        env.machine(),
        ACC_A,
        GoUsagePollFailureCode::RateLimited,
    )
    .await?;
    assert!(
        claim(&env, &context, command_id).await?,
        "free outbox command stays allowed after unrelated paid rate limit"
    );
    release_claim(&env.pool, command_id).await?;
    let submitted = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-transient-continuation",
        "next",
    )
    .await?;
    assert_eq!(submitted.state, crate::model::InputState::Queued);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 2);
    Ok(())
}

#[tokio::test]
async fn free_validation_ignores_old_paid_snapshot_and_reports_source_mismatch() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let (placed, command_id) = placed_and_dispatched_free(&env, &context).await?;
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=$3, hub_received_at=$3
          where owner_id=$1 and account=$2",
    )
    .bind(env.owner())
    .bind(ACC_A)
    .bind(at(-1000))
    .execute(&env.pool)
    .await?;
    assert!(
        claim(&env, &context, command_id).await?,
        "old paid snapshot must not block a free outbox command"
    );
    release_claim(&env.pool, command_id).await?;
    let submitted = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-old-snapshot-continuation",
        "next",
    )
    .await?;
    assert_eq!(submitted.state, crate::model::InputState::Queued);

    sqlx::query(
        "update go_usage_poll_state set source_profile_id=$3
          where owner_id=$1 and account=$2",
    )
    .bind(env.owner())
    .bind(ACC_A)
    .bind(Uuid::now_v7())
    .execute(&env.pool)
    .await?;
    let mismatch = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-source-mismatch-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            mismatch,
            Err(GoAccountError::Named(NamedError::PairConflict(
                "source_mismatch"
            )))
        ),
        "source mismatch stays a binding conflict, not an auth denial: {mismatch:?}"
    );
    Ok(())
}

#[tokio::test]
async fn paid_continuation_rejects_old_snapshot_until_fresh_poll_recovers() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 20, 20, 20)],
    )
    .await?;
    let context = ctx();
    let placed = place_on(
        &env,
        &context,
        "opencode",
        &[AccountIntent::Explicit(ACC_A.to_owned())],
    )
    .await?;
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=$3, hub_received_at=$3
          where owner_id=$1 and account=$2",
    )
    .bind(env.owner())
    .bind(ACC_A)
    .bind(at(-1000))
    .execute(&env.pool)
    .await?;
    let refused = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Explicit(ACC_A.to_owned()),
        "paid-old-snapshot-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "old paid snapshot must refuse continuation: {refused:?}"
    );
    publish_snapshot(&env.pool, env.owner(), env.machine(), ACC_A, 20, 20, 20).await?;
    let recovered = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Explicit(ACC_A.to_owned()),
        "paid-fresh-snapshot-continuation",
        "next",
    )
    .await?;
    assert_eq!(recovered.state, crate::model::InputState::Queued);
    Ok(())
}

#[tokio::test]
async fn auto_placement_outbox_claim_does_not_double_count_own_turn() -> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 92, 92, 92)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    let exec = placed.created.execution.as_ref().expect("execution");
    activate_execution(&env, exec.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(exec.command_id)
    .execute(&env.pool)
    .await?;
    assert!(matches!(
        dispatch(&env, &context, placed.created.conversation_id).await?,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, .. }
            if command_id == placed.submitted.command_id
    ));
    assert!(
        claim(&env, &context, placed.submitted.command_id).await?,
        "outbox claim must not count the already assigned command as a second future turn"
    );
    Ok(())
}

#[tokio::test]
async fn free_auth_denial_survives_transient_timeout_until_successful_recovery() -> TestResult {
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let (placed, command_id) = placed_and_dispatched_free(&env, &context).await?;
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
        ACC_A,
        GoUsagePollFailureCode::Timeout,
    )
    .await?;
    {
        let mut conn = env.pool.acquire().await?;
        let state = go_usage::load_poll_state_in_tx(&mut conn, env.owner(), ACC_A)
            .await?
            .expect("poll state");
        assert_eq!(
            state
                .last_failure
                .as_ref()
                .map(|failure| failure.code.as_str()),
            Some("wire_timeout"),
            "latest poll reporting must remain the accurate timeout"
        );
    }
    let preview_choice = preview_for(&env, &context, &[AccountIntent::Auto])
        .await?
        .chosen_account()
        .map(str::to_owned);
    let claim_allowed = claim(&env, &context, command_id).await?;
    if claim_allowed {
        release_claim(&env.pool, command_id).await?;
    }
    let continuation = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-auth-timeout-continuation",
        "next",
    )
    .await;
    assert!(
        preview_choice.is_none(),
        "free selection must not treat a transient timeout as recovery after auth denial: {preview_choice:?}"
    );
    assert!(
        !claim_allowed,
        "outbox revalidation must refuse recovery after auth denial masked by transient timeout"
    );
    assert!(
        matches!(
            continuation,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(_)))
        ),
        "fresh continuation must refuse after auth denial masked by transient timeout: {continuation:?}"
    );
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);

    publish_snapshot(&env.pool, env.owner(), env.machine(), ACC_A, 20, 20, 20).await?;
    {
        let mut conn = env.pool.acquire().await?;
        let state = go_usage::load_poll_state_in_tx(&mut conn, env.owner(), ACC_A)
            .await?
            .expect("poll state");
        assert!(
            state.last_failure.is_none(),
            "successful matching poll must clear the failure"
        );
    }
    let recovered_preview = preview_for(&env, &context, &[AccountIntent::Auto]).await?;
    assert_eq!(recovered_preview.chosen_account(), Some(ACC_A));
    assert!(
        claim(&env, &context, command_id).await?,
        "successful matching recovery must allow re-claim"
    );
    release_claim(&env.pool, command_id).await?;
    let recovered = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-auth-recovered-after-timeout",
        "next",
    )
    .await?;
    assert_eq!(recovered.state, crate::model::InputState::Queued);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 2);
    Ok(())
}

#[tokio::test]
async fn free_transient_timeout_alone_does_not_block_selection_continuation_or_claim() -> TestResult
{
    let env = setup(&[ACC_A], &["opencode"], &[MODEL_FREE], &[]).await?;
    env.set_policy(vec![candidate("opencode", MODEL_FREE)])
        .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let (placed, command_id) = placed_and_dispatched_free(&env, &context).await?;
    fail_poll(
        &env.pool,
        env.owner(),
        env.machine(),
        ACC_A,
        GoUsagePollFailureCode::Timeout,
    )
    .await?;
    {
        let mut conn = env.pool.acquire().await?;
        let state = go_usage::load_poll_state_in_tx(&mut conn, env.owner(), ACC_A)
            .await?
            .expect("poll state");
        assert_eq!(
            state
                .last_failure
                .as_ref()
                .map(|failure| failure.code.as_str()),
            Some("wire_timeout"),
            "latest poll reporting must remain the accurate timeout"
        );
    }
    let preview = preview_for(&env, &context, &[AccountIntent::Auto]).await?;
    assert_eq!(preview.chosen_account(), Some(ACC_A));
    assert!(
        claim(&env, &context, command_id).await?,
        "a transient timeout alone must not block free outbox revalidation"
    );
    release_claim(&env.pool, command_id).await?;
    let submitted = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "free-transient-timeout-continuation",
        "next",
    )
    .await?;
    assert_eq!(submitted.state, crate::model::InputState::Queued);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 2);
    Ok(())
}

#[tokio::test]
async fn short_task_forecast_places_previewed_choice_and_continuation_keeps_default_duration()
-> TestResult {
    let env = setup(
        &[ACC_A],
        &["opencode"],
        &[MODEL_PAID],
        &[(ACC_A, 60, 60, 60)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    env.set_policy_with_threshold_and_minutes(vec![candidate("opencode", MODEL_PAID)], 100.0, 10)
        .await?;
    sqlx::query(
        "update go_usage_snapshots
            set rolling_resets_at = worker_fetched_at + interval '4 hours'
          where owner_id=$1 and account=$2",
    )
    .bind(env.owner())
    .bind(ACC_A)
    .execute(&env.pool)
    .await?;
    let context = ctx();
    let preview = preview_for(&env, &context, &[AccountIntent::Auto]).await?;
    {
        let decision = preview.decision.as_ref().map_err(|_| "preview decision")?;
        assert_eq!(decision.expected_minutes, 10);
    }
    let preview_choice = preview.selected_choice.clone().ok_or("preview choice")?;
    assert_eq!(preview_choice.account, ACC_A);
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    assert_eq!(placed.choice, preview_choice);
    assert_eq!(placed.submitted.state, crate::model::InputState::Queued);
    let binding = {
        let mut conn = env.pool.acquire().await?;
        crate::go_named::command_binding_in_tx(&mut conn, placed.submitted.command_id)
            .await?
            .expect("command binding")
    };
    assert_eq!(binding.model, preview_choice.model);
    assert_eq!(binding.account, preview_choice.account);
    assert_eq!(binding.harness, preview_choice.harness);
    let content: Value = sqlx::query_scalar("select content from inputs where id=$1")
        .bind(placed.submitted.input_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(content, serde_json::to_value(text("hello"))?);
    assert_eq!(assignment_count(&env.pool, env.owner(), ACC_A).await?, 1);

    let continuation = submit_continuation(
        &env,
        &context,
        placed.created.conversation_id,
        &placed.choice,
        &AccountIntent::Auto,
        "short-task-continuation",
        "next",
    )
    .await;
    assert!(
        matches!(
            continuation,
            Err(GoAccountError::Named(NamedError::QuotaUnavailable(
                "forecast_blocked"
            )))
        ),
        "continuation must keep the default 60-minute forecast admission: {continuation:?}"
    );
    Ok(())
}

#[tokio::test]
async fn auto_paid_named_wake_reserves_turn_and_blocks_intervening_cross_harness_load() -> TestResult
{
    let env = setup(
        &[ACC_A],
        &["opencode", "pi"],
        &[MODEL_PAID],
        &[(ACC_A, 85, 85, 85)],
    )
    .await?;
    env.save_permissions(ACC_A, true, true).await?;
    let context = ctx();
    let placed = place_on(&env, &context, "opencode", &[AccountIntent::Auto]).await?;
    let exec = placed.created.execution.as_ref().expect("execution");
    activate_execution(&env, exec.execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(exec.command_id)
    .execute(&env.pool)
    .await?;
    assert!(matches!(
        dispatch(&env, &context, placed.created.conversation_id).await?,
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
        let completion = crate::quota_turns::complete_turn_in_tx(
            &mut tx,
            env.owner(),
            placed.submitted.command_id,
            at(11),
        )
        .await?;
        assert!(matches!(
            completion,
            crate::quota_turns::TurnCompletion::Completed { .. }
        ));
        tx.commit().await?;
    }
    sqlx::query(
        "update conversations
            set crunch_enabled=true, resume_pending=true, resume_pending_until=null,
                resume_intent_generation=0
          where id=$1",
    )
    .bind(placed.created.conversation_id)
    .execute(&env.pool)
    .await?;
    sqlx::query("delete from quota_conversation_state where conversation_id=$1")
        .bind(placed.created.conversation_id)
        .execute(&env.pool)
        .await?;
    let job_id = Uuid::now_v7();
    let job = crate::scheduler::ClaimedJob {
        id: job_id,
        kind: crate::scheduler::JobKind::Wake,
        owner_id: env.owner(),
        conversation_id: Some(placed.created.conversation_id),
        run_at: Utc::now(),
        payload: json!({
            "provider": "opencode",
            "account": ACC_A,
            "window": "weekly",
            "verified": true
        }),
        attempts: 0,
    };
    let wake_outcome = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let outcome = crate::crunch::handle_wake_in_tx_with_named_context(
            &mut tx,
            &job,
            &LimitsConfig::default(),
            Utc::now(),
            Uuid::now_v7(),
            Some(&context),
        )
        .await?;
        tx.commit().await?;
        outcome
    };
    let crate::crunch::JobOutcome::Done(result) = wake_outcome else {
        panic!("expected named wake done, got {wake_outcome:?}");
    };
    let wake_input_id = Uuid::parse_str(result["input_id"].as_str().expect("wake input id"))?;
    let wake_command_id: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(wake_input_id)
        .fetch_one(&env.pool)
        .await?;

    env.set_policy(vec![candidate("pi", MODEL_PAID)]).await?;
    let intervening = place_on(&env, &context, "pi", &[AccountIntent::Auto]).await;
    assert!(
        matches!(intervening, Err(GoAccountError::Route(_))),
        "intervening Pi Auto load must see the wake reservation and be refused: {intervening:?}"
    );
    let wake_assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where turn_id=$1")
            .bind(wake_command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(
        wake_assignments, 1,
        "named wake must reserve its first paid turn atomically"
    );
    let before_dispatch = workload(&env.pool, env.owner(), ACC_A).await?;
    assert_eq!(before_dispatch.active_paid, 1);
    assert_eq!(before_dispatch.awaiting_reflection_paid, 1);
    let dispatched = dispatch(&env, &context, placed.created.conversation_id).await?;
    assert!(matches!(
        dispatched,
        crate::delivery::dispatch::DispatchOutcome::Dispatched { command_id, .. }
            if command_id == wake_command_id
    ));
    let after_dispatch = workload(&env.pool, env.owner(), ACC_A).await?;
    assert_eq!(
        after_dispatch.active_paid, 1,
        "dispatch must not double count the wake turn"
    );
    assert_eq!(after_dispatch.awaiting_reflection_paid, 1);
    let wake_command_assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where turn_id=$1")
            .bind(wake_command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(wake_command_assignments, 1);
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and idempotency_key=$2",
    )
    .bind(placed.created.conversation_id)
    .bind(format!("wake:{job_id}"))
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(wake_inputs, 1, "no lost or duplicated wake input");
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn migration_0213_backfills_known_hard_failures_and_preserves_reporting(
    pool: PgPool,
) -> TestResult {
    let old = sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 213)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await?;
    let owner = crate::testkit::seed(&pool).await.owner_id;
    let failed_at = whole_micros(at(5));
    let due_at = whole_micros(at(300));
    for (account, code, attempt, retry) in [
        (
            "go-auth",
            Some("wire_unauthorized"),
            Some(4_i64),
            None::<i32>,
        ),
        (
            "go-wire-source",
            Some("wire_source_changed"),
            Some(5_i64),
            None::<i32>,
        ),
        (
            "go-internal-source",
            Some("source_changed"),
            Some(6_i64),
            None::<i32>,
        ),
        ("go-timeout", Some("wire_timeout"), Some(7_i64), None),
        (
            "go-rate",
            Some("wire_rate_limited"),
            Some(8_i64),
            Some(120_i32),
        ),
        ("go-clean", None, None, None),
    ] {
        if let Some(code) = code {
            sqlx::query(
                "insert into go_usage_poll_state
                   (owner_id, provider, account, last_failure_at, last_failure_attempt,
                    last_failure_code, last_failure_retry_after_seconds, next_due_at)
                 values($1, 'opencode', $2, $3, $4, $5, $6, $7)",
            )
            .bind(owner)
            .bind(account)
            .bind(failed_at)
            .bind(attempt.expect("failure attempt"))
            .bind(code)
            .bind(retry)
            .bind(due_at)
            .execute(&pool)
            .await?;
        } else {
            sqlx::query(
                "insert into go_usage_poll_state(owner_id, provider, account)
                 values($1, 'opencode', $2)",
            )
            .bind(owner)
            .bind(account)
            .execute(&pool)
            .await?;
        }
    }

    crate::db::MIGRATOR.run(&pool).await?;

    let expected = [
        (
            "go-auth",
            Some("wire_unauthorized"),
            Some("wire_unauthorized"),
            Some(4_i64),
            None,
            Some(failed_at),
            Some(due_at),
        ),
        (
            "go-wire-source",
            Some("wire_source_changed"),
            Some("wire_source_changed"),
            Some(5_i64),
            None,
            Some(failed_at),
            Some(due_at),
        ),
        (
            "go-internal-source",
            Some("source_changed"),
            None,
            Some(6_i64),
            None,
            Some(failed_at),
            Some(due_at),
        ),
        (
            "go-timeout",
            Some("wire_timeout"),
            None,
            Some(7_i64),
            None,
            Some(failed_at),
            Some(due_at),
        ),
        (
            "go-rate",
            Some("wire_rate_limited"),
            None,
            Some(8_i64),
            Some(120),
            Some(failed_at),
            Some(due_at),
        ),
        ("go-clean", None, None, None, None, None, None),
    ];
    #[derive(sqlx::FromRow)]
    struct MigrationRow {
        last_failure_code: Option<String>,
        hard_failure_code: Option<String>,
        last_failure_attempt: Option<i64>,
        last_failure_retry_after_seconds: Option<i32>,
        last_failure_at: Option<DateTime<Utc>>,
        next_due_at: Option<DateTime<Utc>>,
    }
    for (account, last_code, hard_code, attempt, retry_after, failure_at, next_due) in expected {
        let row: MigrationRow = sqlx::query_as(
            "select last_failure_code, hard_failure_code, last_failure_attempt,
                    last_failure_retry_after_seconds, last_failure_at, next_due_at
               from go_usage_poll_state
              where owner_id=$1 and provider='opencode' and account=$2",
        )
        .bind(owner)
        .bind(account)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            row.last_failure_code,
            last_code.map(str::to_owned),
            "{account}"
        );
        assert_eq!(
            row.hard_failure_code,
            hard_code.map(str::to_owned),
            "{account}"
        );
        assert_eq!(row.last_failure_attempt, attempt, "{account}");
        assert_eq!(
            row.last_failure_retry_after_seconds, retry_after,
            "{account}"
        );
        assert_eq!(row.last_failure_at, failure_at, "{account}");
        assert_eq!(row.next_due_at, next_due, "{account}");
    }

    for invalid in ["wire_timeout", "source_changed"] {
        let error = sqlx::query(
            "update go_usage_poll_state set hard_failure_code=$2
              where owner_id=$1 and provider='opencode' and account='go-auth'",
        )
        .bind(owner)
        .bind(invalid)
        .execute(&pool)
        .await
        .expect_err("non-hard code must be rejected by constraint");
        let error = error.as_database_error().expect("database error");
        assert_eq!(
            error.constraint(),
            Some("go_usage_poll_state_hard_failure_code_valid")
        );
    }
    Ok(())
}
