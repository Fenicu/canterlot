use super::*;

use std::time::Duration;

use canterlot_proto::go_declarations::SCHEMA_VERSION;
use canterlot_proto::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoSourceDeclaration, GoSourceState,
    GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus,
    command as proto_command,
};
use chrono::Duration as ChronoDuration;
use sqlx::PgPool;

use crate::config::HubTimers;
use crate::delivery::ContentBlock;
use crate::delivery::dispatch::BlockReason;
use crate::delivery::receipts::{
    ApplyOutcome, InputReceipt, apply_input_receipt, apply_run_finished,
};
use crate::go_declarations::{self, DeclarationOutcome};
use crate::go_usage::{
    self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
    RecordedPollReply,
};
use crate::model::{ExecutionState, InputState, RunSlot};
use crate::outbox::{self, CommandRow, OutboxError};
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::GO_SUBSCRIPTION;
use crate::quota_turns::{self, TurnCompletion};
use crate::testkit::{self, Seed};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const PROFILE: Uuid = Uuid::from_u128(0x4520_0000_0000_7000_8000_0000_0000_0001);
const REV_A: Uuid = Uuid::from_u128(0x4520_0000_0000_7000_8000_0000_0000_0002);
const REV_B: Uuid = Uuid::from_u128(0x4520_0000_0000_7000_8000_0000_0000_0003);
const CONNECTION: Uuid = Uuid::from_u128(0x4520_0000_0000_7000_8000_0000_0000_0004);
const RESTORE: Uuid = Uuid::from_u128(0x4520_0000_0000_7000_8000_0000_0000_0005);
const ACCOUNT: &str = "go-primary";
const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";
const CANARY: &str = "PRIVATE_NAMED_GO_BODY_CANARY";

fn at(seconds: i64) -> DateTime<Utc> {
    Utc::now() - ChronoDuration::seconds(60) + ChronoDuration::seconds(seconds)
}

fn text(value: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: value.into() }]
}

fn gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
    }
}

fn old_gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    }
}

struct TestAuthority;

impl NamedAuthority for TestAuthority {
    fn authorize<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _conversation_id: Uuid,
        _choice: &'a AuthorizedGoChoice,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NamedError>> + Send + 'a>>
    {
        Box::pin(async { Ok(()) })
    }

    fn resolve_price<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _owner_id: Uuid,
        model: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<GoPricing, NamedError>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(if model.ends_with("-free") {
                GoPricing::Free
            } else {
                GoPricing::Paid
            })
        })
    }
}

fn validation_context_with_stale(stale_after: Duration) -> NamedValidationContext {
    NamedValidationContext::with_authority(
        CONNECTION,
        RESTORE,
        stale_after,
        std::sync::Arc::new(TestAuthority),
    )
}

fn validation_context() -> NamedValidationContext {
    validation_context_with_stale(Duration::from_secs(300))
}

async fn declarations(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    profile: Uuid,
    revision: Uuid,
    models: &[&str],
) -> TestResult {
    declarations_on(pool, owner, machine, CONNECTION, profile, revision, models).await
}

async fn declarations_on(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection_id: Uuid,
    profile: Uuid,
    revision: Uuid,
    models: &[&str],
) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        connection_id,
        RESTORE,
        true,
        Some(&GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![GoSourceDeclaration {
                account: ACCOUNT.into(),
                profile_id: profile.to_string(),
                binding_revision: revision.to_string(),
                source_state: GoSourceState::Ready as i32,
            }],
            launches: vec![GoLaunchDeclaration {
                harness: "opencode".into(),
                account: ACCOUNT.into(),
                profile_id: profile.to_string(),
                binding_revision: revision.to_string(),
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
            }],
        }),
        at(0),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    Ok(())
}

async fn declarations_with_efforts(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    profile: Uuid,
    revision: Uuid,
    models: &[(&str, &[&str], &str)],
) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        CONNECTION,
        RESTORE,
        true,
        Some(&GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![GoSourceDeclaration {
                account: ACCOUNT.into(),
                profile_id: profile.to_string(),
                binding_revision: revision.to_string(),
                source_state: GoSourceState::Ready as i32,
            }],
            launches: vec![GoLaunchDeclaration {
                harness: "opencode".into(),
                account: ACCOUNT.into(),
                profile_id: profile.to_string(),
                binding_revision: revision.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: models
                    .iter()
                    .map(|(model, _, _)| (*model).to_owned())
                    .collect(),
                model_details: models
                    .iter()
                    .map(
                        |(model, efforts, default)| canterlot_proto::worker::v1::GoLaunchModel {
                            model: (*model).to_owned(),
                            efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
                            default_effort: (*default).to_owned(),
                        },
                    )
                    .collect(),
            }],
        }),
        at(0),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    Ok(())
}

async fn mark_named(pool: &PgPool, owner: Uuid, machine: Uuid) -> TestResult {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1,'opencode',$2,'named',$3,$4,$5,$3)
         on conflict (owner_id, provider, account) do update set
           mode='named', converted_at=excluded.converted_at,
           confirmation_id=excluded.confirmation_id,
           polling_machine_id=excluded.polling_machine_id,
           updated_at=excluded.updated_at",
    )
    .bind(owner)
    .bind(ACCOUNT)
    .bind(at(0))
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(pool)
    .await?;
    Ok(())
}

async fn publish_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    profile: Uuid,
    revision: Uuid,
) -> TestResult {
    publish_snapshot_on(pool, owner, machine, profile, revision, CONNECTION).await
}

async fn publish_snapshot_on(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    profile: Uuid,
    revision: Uuid,
    connection_id: Uuid,
) -> TestResult {
    let connection = AuthenticatedConnection {
        machine_id: machine,
        connection_id,
    };
    let mut tx = crate::db::begin(pool).await?;
    go_usage::set_poll_source_in_tx(
        &mut tx,
        owner,
        ACCOUNT,
        PollSource {
            machine_id: machine,
            profile_id: profile,
            binding_revision: revision,
        },
        at(0),
    )
    .await?;
    sqlx::query("update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2")
        .bind(owner)
        .bind(ACCOUNT)
        .execute(&mut *tx)
        .await?;
    go_usage::request_poll_in_tx(&mut tx, owner, ACCOUNT, at(0)).await?;
    tx.commit().await?;
    let started = start_snapshot(pool, owner, connection, 0).await?;
    publish_started_snapshot(pool, owner, connection, &started, 0).await
}

async fn start_snapshot(
    pool: &PgPool,
    owner: Uuid,
    connection: AuthenticatedConnection,
    seconds: i64,
) -> Result<go_usage::StartedPoll, Box<dyn std::error::Error + Send + Sync>> {
    let mut tx = crate::db::begin(pool).await?;
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: owner,
            account: ACCOUNT.into(),
            connection,
            restore_generation: RESTORE,
            reply_deadline: at(seconds + 60),
        },
        at(seconds),
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected started poll, got {other:?}"),
    };
    tx.commit().await?;
    Ok(started)
}

async fn publish_started_snapshot(
    pool: &PgPool,
    owner: Uuid,
    connection: AuthenticatedConnection,
    started: &go_usage::StartedPoll,
    seconds: i64,
) -> TestResult {
    let window = |percent: u32, reset: DateTime<Utc>| GoUsagePollWindow {
        status: GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    };
    let fetched = at(seconds + 2);
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).expect("positive ms"),
            rolling: Some(window(30, fetched + ChronoDuration::hours(4))),
            weekly: Some(window(40, fetched + ChronoDuration::days(6))),
            monthly: Some(window(20, fetched + ChronoDuration::days(20))),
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
            hub_received_at: at(seconds + 6),
            next_due_at: at(seconds + 300),
        },
        &reply,
    )
    .await?;
    assert!(matches!(recorded, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}

struct Env {
    pool: PgPool,
    seed: Seed,
    choice: AuthorizedGoChoice,
}

async fn choice_for(
    pool: &PgPool,
    seed: &Seed,
    profile: Uuid,
    revision: Uuid,
    model: &str,
    pricing: GoPricing,
) -> Result<AuthorizedGoChoice, NamedError> {
    let mut conn = pool.acquire().await.map_err(NamedError::Db)?;
    let launch = go_declarations::load_launch_set_in_tx(
        &mut conn,
        seed.owner_id,
        seed.machine_id,
        CONNECTION,
        RESTORE,
        "opencode",
        ACCOUNT,
    )
    .await?
    .ok_or(NamedError::DeclarationMissing)?;
    Ok(AuthorizedGoChoice::new(
        seed.owner_id,
        seed.machine_id,
        "opencode",
        ACCOUNT,
        profile,
        revision,
        launch.account_revision,
        launch.catalog_generation,
        model,
        pricing,
    ))
}

async fn setup(
    model: &str,
    pricing: GoPricing,
) -> Result<Env, Box<dyn std::error::Error + Send + Sync>> {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id)
         values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(RESTORE)
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "update conversations set harness='opencode', model=$2, effort='medium', workdir='/tmp/w' where id=$1",
    )
    .bind(seed.conversation_id)
    .bind(model)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode','owner')
         on conflict do nothing",
    )
    .execute(&pool)
    .await?;
    declarations(
        &pool,
        seed.owner_id,
        seed.machine_id,
        PROFILE,
        REV_A,
        &[MODEL_PAID, MODEL_FREE],
    )
    .await?;
    mark_named(&pool, seed.owner_id, seed.machine_id).await?;
    publish_snapshot(&pool, seed.owner_id, seed.machine_id, PROFILE, REV_A).await?;
    let choice = choice_for(&pool, &seed, PROFILE, REV_A, model, pricing).await?;
    Ok(Env { pool, seed, choice })
}

async fn bind(env: &Env, choice: &AuthorizedGoChoice) -> Result<NamedChatBinding, NamedError> {
    let mut tx = crate::db::begin(&env.pool).await.map_err(NamedError::Db)?;
    let binding = match bind_chat_in_tx(
        &mut tx,
        choice.owner_id,
        env.seed.conversation_id,
        choice,
        at(10),
        &validation_context(),
    )
    .await
    {
        Ok(binding) => binding,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(error);
        }
    };
    tx.commit().await.map_err(NamedError::Db)?;
    Ok(binding)
}

async fn start(
    env: &Env,
    choice: &AuthorizedGoChoice,
) -> Result<StartedNamedExecution, NamedError> {
    let mut tx = crate::db::begin(&env.pool).await.map_err(NamedError::Db)?;
    let started = match start_execution_in_tx(
        &mut tx,
        choice.owner_id,
        env.seed.conversation_id,
        choice,
        Uuid::now_v7(),
        at(10),
        &validation_context(),
    )
    .await
    {
        Ok(started) => started,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(error);
        }
    };
    tx.commit().await.map_err(NamedError::Db)?;
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        crate::executions::set_state(&env.pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .map_err(|error| NamedError::Db(sqlx::Error::InvalidArgument(error.to_string())))?;
    }
    // В настоящем потоке это делает факт кадра Running; в модульном стенде старт
    // команды закрывается тем же переходом, чтобы не висеть pending.
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}'
          where id=$1 and kind='go_start' and delivery_state<>'completed'",
    )
    .bind(started.command_id)
    .execute(&env.pool)
    .await
    .map_err(NamedError::Db)?;
    Ok(started)
}

async fn stop_execution(env: &Env, execution_id: Uuid) -> Result<(), NamedError> {
    crate::executions::set_state(
        &env.pool,
        execution_id,
        ExecutionState::Stopping,
        None,
        Uuid::now_v7(),
    )
    .await
    .map_err(|error| NamedError::Db(sqlx::Error::InvalidArgument(error.to_string())))?;
    crate::executions::set_state(
        &env.pool,
        execution_id,
        ExecutionState::Stopped,
        Some("user_stop"),
        Uuid::now_v7(),
    )
    .await
    .map_err(|error| NamedError::Db(sqlx::Error::InvalidArgument(error.to_string())))?;
    Ok(())
}

async fn submit(
    env: &Env,
    choice: &AuthorizedGoChoice,
    key: &str,
    value: &str,
) -> Result<SubmittedInput, NamedError> {
    submit_with_effort(env, choice, key, value, None).await
}

async fn submit_with_effort(
    env: &Env,
    choice: &AuthorizedGoChoice,
    key: &str,
    value: &str,
    target_effort: Option<&str>,
) -> Result<SubmittedInput, NamedError> {
    submit_with_effort_at(env, choice, key, value, target_effort, at(10)).await
}

async fn submit_with_effort_at(
    env: &Env,
    choice: &AuthorizedGoChoice,
    key: &str,
    value: &str,
    target_effort: Option<&str>,
    received_at: DateTime<Utc>,
) -> Result<SubmittedInput, NamedError> {
    let req = SubmitInput {
        owner_id: env.seed.owner_id,
        conversation_id: env.seed.conversation_id,
        idempotency_key: key.to_owned(),
        content: text(value),
        received_at,
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let mut tx = crate::db::begin(&env.pool).await.map_err(NamedError::Db)?;
    let submitted = match submit_input_with_effort_in_tx(
        &mut tx,
        &req,
        choice,
        at(10),
        &validation_context(),
        target_effort,
    )
    .await
    {
        Ok(submitted) => submitted,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(error);
        }
    };
    tx.commit().await.map_err(NamedError::Db)?;
    Ok(submitted)
}

async fn dispatch_named(env: &Env) -> Result<DispatchOutcome, sqlx::Error> {
    dispatch_named_next(&env.pool, env.seed.conversation_id, gate()).await
}

async fn dispatch_named_next(
    pool: &PgPool,
    conversation_id: Uuid,
    gate: GateInputs,
) -> Result<DispatchOutcome, sqlx::Error> {
    crate::delivery::dispatch::dispatch_next_with_named_context(
        pool,
        conversation_id,
        gate,
        Some(validation_context()),
        Uuid::now_v7(),
    )
    .await
}

async fn read_chat(pool: &PgPool, id: Uuid) -> Result<Option<NamedChatBinding>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    chat_binding_in_tx(&mut conn, id).await
}

async fn read_execution(
    pool: &PgPool,
    id: Uuid,
) -> Result<Option<NamedExecutionBinding>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    execution_binding_in_tx(&mut conn, id).await
}

async fn read_command(pool: &PgPool, id: Uuid) -> Result<Option<NamedCommandBinding>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    command_binding_in_tx(&mut conn, id).await
}

async fn command_row(pool: &PgPool, id: Uuid) -> Result<CommandRow, sqlx::Error> {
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

fn registry_with(machine: Uuid, capabilities: &[&str]) -> (Registry, testkit::FakeSession) {
    let registry = Registry::new(HubTimers::default());
    let session = testkit::fake_session(&registry, machine, capabilities, false);
    (registry, session)
}

async fn command_count(pool: &PgPool, conversation: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
}

async fn assignment_state(
    pool: &PgPool,
    command: Uuid,
) -> Result<Option<(String, Option<i64>)>, sqlx::Error> {
    sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
        .bind(command)
        .fetch_optional(pool)
        .await
}

#[tokio::test]
async fn named_binding_start_first_input_and_protocol_are_exact() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    // Одних объявлений и каталога мало: без подтверждённой именованной пары привязки нет.
    let mut tx = crate::db::begin(&env.pool).await?;
    sqlx::query("delete from quota_pair_lifecycle where owner_id=$1")
        .bind(env.seed.owner_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert!(matches!(
        bind(&env, &env.choice).await,
        Err(NamedError::PairNotNamed)
    ));
    mark_named(&env.pool, env.seed.owner_id, env.seed.machine_id).await?;

    let chat = bind(&env, &env.choice).await?;
    assert_eq!(chat.machine_id, env.seed.machine_id);
    assert_eq!(chat.harness, "opencode");
    assert_eq!(chat.account, ACCOUNT);
    assert_eq!(chat.profile_id, PROFILE);
    assert_eq!(chat.current_binding_revision, REV_A);

    // Другое назначение того же чата — явный неизменяемый конфликт, исходная строка цела.
    let mut wrong = env.choice.clone();
    wrong.profile_id = Uuid::now_v7();
    assert!(matches!(
        bind(&env, &wrong).await,
        Err(NamedError::ImmutableConflict("chat_binding"))
    ));
    let mut conn = env.pool.acquire().await?;
    assert_eq!(
        chat_binding_in_tx(&mut conn, env.seed.conversation_id)
            .await?
            .expect("chat"),
        chat
    );
    drop(conn);

    let started = start(&env, &env.choice).await?;
    assert_eq!(started.generation, 1);
    let execution = read_execution(&env.pool, started.execution_id)
        .await?
        .expect("execution binding");
    assert_eq!(execution.binding_revision, REV_A);
    assert_eq!(execution.model, MODEL_PAID);
    assert_eq!(execution.pricing, "paid");
    let start_command = read_command(&env.pool, started.command_id)
        .await?
        .expect("start command binding");
    assert_eq!(start_command.kind, "go_start");
    assert_eq!(start_command.execution_id, Some(started.execution_id));
    assert_eq!(start_command.execution_generation, Some(started.generation));

    let first = submit(&env, &env.choice, "first", "hello").await?;
    let pending = read_command(&env.pool, first.command_id)
        .await?
        .expect("input command binding");
    assert_eq!(pending.kind, "go_input");
    assert_eq!(pending.execution_id, None);
    assert_eq!(pending.model, MODEL_PAID);

    // Выдача без согласованной возможности — явная блокировка, не старый запуск.
    assert!(matches!(
        dispatch_named_next(&env.pool, env.seed.conversation_id, old_gate()).await?,
        DispatchOutcome::Blocked(reasons) if reasons.contains(&BlockReason::CapabilityMissing { input_id: first.input_id })
    ));
    let unchanged = read_command(&env.pool, first.command_id)
        .await?
        .expect("input command binding");
    assert_eq!(unchanged.execution_id, None);

    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, execution_id, .. }
            if command_id == first.command_id && execution_id == started.execution_id
    ));

    // Старый воркер не получает ни именованный вид, ни его обычную подмену.
    let old_row = command_row(&env.pool, first.command_id).await?;
    let (old_registry, _old) = registry_with(env.seed.machine_id, &["pilot_v1"]);
    assert!(matches!(
        outbox::to_proto_for_session(&old_row, &old_registry),
        Err(OutboxError::CapabilityMissing)
    ));
    let (good_registry, _good) =
        registry_with(env.seed.machine_id, &["pilot_v1", "go_execution_v1"]);
    let proto = outbox::to_proto_for_session(&old_row, &good_registry)?;
    let Some(proto_command::Kind::GoInput(go)) = &proto.kind else {
        panic!("expected dedicated GoInput kind");
    };
    assert_eq!(
        go.binding.as_ref().expect("binding").profile_id,
        PROFILE.to_string()
    );
    assert_eq!(go.binding.as_ref().expect("binding").model, MODEL_PAID);
    let dispatched = read_command(&env.pool, first.command_id)
        .await?
        .expect("dispatched binding");
    assert_eq!(dispatched.execution_id, Some(started.execution_id));
    assert_eq!(dispatched.execution_generation, Some(started.generation));
    assert_eq!(dispatched.model, MODEL_PAID);
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("assigned".into(), None))
    );

    // Старт и первый ввод одного хода не удваивают нагрузку.
    let workload = {
        let mut conn = env.pool.acquire().await?;
        quota_turns::turn_workload_in_tx(
            &mut conn,
            env.seed.owner_id,
            &QuotaPair::new(GO_SUBSCRIPTION, ACCOUNT)?,
        )
        .await?
    };
    assert_eq!(workload.active_paid, 1);

    // Старый обычный ввод в именованный чат не создаёт обходную команду.
    let legacy = crate::delivery::submit_input(
        &env.pool,
        SubmitInput {
            owner_id: env.seed.owner_id,
            conversation_id: env.seed.conversation_id,
            idempotency_key: "legacy".into(),
            content: text("legacy"),
            received_at: at(10),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await;
    assert!(matches!(
        legacy,
        Err(crate::delivery::SubmitError::InvalidRequest {
            reason: "named_conversation"
        })
    ));
    // Старое управление моделью тоже не проскакивает мимо именованной привязки.
    assert!(matches!(
        crate::conversations::change_settings(
            &env.pool,
            env.seed.owner_id,
            env.seed.conversation_id,
            "legacy-settings",
            crate::conversations::SettingsPatch {
                model: Some(MODEL_FREE.into()),
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await,
        Err(crate::conversations::SettingsError::NamedConversation)
    ));
    let _ = command_count(&env.pool, env.seed.conversation_id).await?;
    Ok(())
}

#[tokio::test]
async fn stale_declaration_is_rejected_before_dispatch_without_overwrite() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "stale", "hello").await?;
    // Источник объявил новую ревизию до выдачи уже сохранённой команды.
    declarations(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_B,
        &[MODEL_PAID, MODEL_FREE],
    )
    .await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Blocked(reasons) if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
    ));
    let input: (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(first.input_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(
        input,
        ("rejected".into(), Some("source_revision_changed".into()))
    );
    let binding = read_command(&env.pool, first.command_id)
        .await?
        .expect("binding intact");
    assert_eq!(binding.binding_revision, REV_A);
    assert_eq!(binding.execution_id, None);
    let execution = read_execution(&env.pool, started.execution_id)
        .await?
        .expect("execution binding intact");
    assert_eq!(execution.binding_revision, REV_A);
    assert_eq!(assignment_state(&env.pool, first.command_id).await?, None);
    let command: (String, i32) =
        sqlx::query_as("select delivery_state, dispatch_attempt from commands where id=$1")
            .bind(first.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(command, ("completed".into(), 0));
    Ok(())
}

#[tokio::test]
async fn free_to_paid_model_switch_rechecks_price_and_quota_before_dispatch() -> TestResult {
    let env = setup(MODEL_FREE, GoPricing::Free).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "first-free", "free").await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, .. } if command_id == first.command_id
    ));
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, first.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    apply_run_finished(
        &env.pool,
        started.execution_id,
        first.command_id,
        Uuid::now_v7(),
    )
    .await?;
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        let completion =
            quota_turns::complete_turn_in_tx(&mut tx, env.seed.owner_id, first.command_id, at(11))
                .await?;
        assert!(matches!(
            completion,
            TurnCompletion::Completed {
                advanced_completion: false,
                ..
            }
        ));
        tx.commit().await?;
    }

    // Явная смена модели в том же профиле: теперь платная цена и свежие окна обязательны.
    let mut paid_choice = env.choice.clone();
    paid_choice.model = MODEL_PAID.into();
    paid_choice.pricing = GoPricing::Paid;
    let second = submit(&env, &paid_choice, "second-paid", CANARY).await?;
    let binding = read_command(&env.pool, second.command_id)
        .await?
        .expect("paid binding");
    assert_eq!(binding.model, MODEL_PAID);
    assert_eq!(binding.pricing, "paid");
    assert_eq!(binding.execution_id, None);
    // Пока платный снимок устарел, выдача не отправляет команду и не создаёт ход.
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=$3, hub_received_at=$3
          where owner_id=$1 and account=$2",
    )
    .bind(env.seed.owner_id)
    .bind(ACCOUNT)
    .bind(at(-1000))
    .execute(&env.pool)
    .await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Blocked(reasons) if reasons.contains(&BlockReason::NamedBinding("quota_unavailable"))
    ));
    assert_eq!(assignment_state(&env.pool, second.command_id).await?, None);
    let waiting: (String, i32) =
        sqlx::query_as("select i.state, c.dispatch_attempt from inputs i join commands c on c.id=i.command_id where i.id=$1")
            .bind(second.input_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(waiting, ("queued".into(), 0));
    // Свежий снимок разрешает отправку той же неизменяемой команды.
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=$3, hub_received_at=$4
          where owner_id=$1 and account=$2",
    )
    .bind(env.seed.owner_id)
    .bind(ACCOUNT)
    .bind(at(0))
    .bind(at(6))
    .execute(&env.pool)
    .await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. } if command_id == second.command_id
    ));
    assert_eq!(
        assignment_state(&env.pool, second.command_id).await?,
        Some(("assigned".into(), None))
    );
    Ok(())
}

#[tokio::test]
async fn same_profile_model_switch_requires_and_carries_valid_target_effort() -> TestResult {
    let mut env = setup(MODEL_PAID, GoPricing::Paid).await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["low"], "low"),
        ],
    )
    .await?;
    env.choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "effort-first", "hello").await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, .. } if command_id == first.command_id
    ));
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, first.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    apply_run_finished(
        &env.pool,
        started.execution_id,
        first.command_id,
        Uuid::now_v7(),
    )
    .await?;
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        quota_turns::complete_turn_in_tx(&mut tx, env.seed.owner_id, first.command_id, at(11))
            .await?;
        tx.commit().await?;
    }
    let free_choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_FREE,
        GoPricing::Free,
    )
    .await?;
    let commands_before = command_count(&env.pool, env.seed.conversation_id).await?;
    assert!(matches!(
        submit_with_effort(&env, &free_choice, "switch-no-effort", CANARY, None).await,
        Err(NamedError::Invalid("effort_not_declared"))
    ));
    assert!(matches!(
        submit_with_effort(
            &env,
            &free_choice,
            "switch-bad-effort",
            CANARY,
            Some("medium")
        )
        .await,
        Err(NamedError::Invalid("effort_not_declared"))
    ));
    assert_eq!(
        command_count(&env.pool, env.seed.conversation_id).await?,
        commands_before
    );
    let switched =
        submit_with_effort(&env, &free_choice, "switch-low-effort", CANARY, Some("low")).await?;
    let binding = read_command(&env.pool, switched.command_id)
        .await?
        .expect("switch binding");
    assert_eq!(binding.model, MODEL_FREE);
    assert_eq!(binding.pricing, "free");
    let row = command_row(&env.pool, switched.command_id).await?;
    assert_eq!(
        row.payload["settings"]["model"],
        serde_json::json!(MODEL_FREE)
    );
    assert_eq!(row.payload["settings"]["effort"], serde_json::json!("low"));
    let (pending, settings_rev): (serde_json::Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(pending["model"], serde_json::json!(MODEL_FREE));
    assert_eq!(pending["effort"], serde_json::json!("low"));
    assert_eq!(settings_rev, 1);
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        let pending_switch = continuation_choice_in_tx(
            &mut tx,
            env.seed.owner_id,
            env.seed.conversation_id,
            &validation_context(),
        )
        .await;
        tx.rollback().await?;
        assert!(matches!(
            pending_switch,
            Err(NamedError::ImmutableConflict("pending_model"))
        ));
    }
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, .. } if command_id == switched.command_id
    ));
    let (model, effort, _pending, settings_rev): (String, String, serde_json::Value, i64) =
        sqlx::query_as(
            "select model, effort, pending_settings, settings_rev from conversations where id=$1",
        )
        .bind(env.seed.conversation_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(effort, "medium");
    let row = command_row(&env.pool, switched.command_id).await?;
    assert!(
        claim_named(&env, &row, validation_context()).await?,
        "target effort must be rechecked on the bound input, not the old conversation effort"
    );
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(switched.command_id)
        .execute(&env.pool)
        .await?;
    for receipt in [InputReceipt::Stored, InputReceipt::TransmissionStarted] {
        apply_input_receipt(&env.pool, switched.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    apply_input_receipt(
        &env.pool,
        switched.command_id,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    let (model, effort, pending): (String, String, serde_json::Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_FREE);
    assert_eq!(effort, "low");
    assert!(pending.get("model").is_none());
    assert!(pending.get("effort").is_none());
    assert!(settings_rev >= 1);
    let execution = read_execution(&env.pool, started.execution_id)
        .await?
        .expect("start binding");
    assert_eq!(execution.model, MODEL_PAID);
    assert_eq!(execution.pricing, "paid");
    let mut tx = crate::db::begin(&env.pool).await?;
    let (continuation, _) = continuation_choice_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        &validation_context(),
    )
    .await?;
    tx.rollback().await?;
    assert_eq!(continuation.model, MODEL_FREE);
    assert_eq!(continuation.pricing, GoPricing::Free);
    Ok(())
}

#[tokio::test]
async fn model_switch_target_effort_is_rechecked_before_dispatch() -> TestResult {
    let mut env = setup(MODEL_PAID, GoPricing::Paid).await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["low"], "low"),
        ],
    )
    .await?;
    env.choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    bind(&env, &env.choice).await?;
    let _started = start(&env, &env.choice).await?;
    let free_choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_FREE,
        GoPricing::Free,
    )
    .await?;
    let switched = submit_with_effort(
        &env,
        &free_choice,
        "switch-before-change",
        CANARY,
        Some("low"),
    )
    .await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["high"], "high"),
        ],
    )
    .await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Blocked(reasons)
            if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
    ));
    let (state, attempt): (String, i32) = sqlx::query_as(
        "select i.state, c.dispatch_attempt from inputs i join commands c on c.id=i.command_id where i.id=$1",
    )
    .bind(switched.input_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(state, "rejected");
    assert_eq!(attempt, 0);
    Ok(())
}

#[tokio::test]
async fn named_submit_idempotency_rejects_changed_effort_and_model_without_side_effects()
-> TestResult {
    const MODEL_ALT: &str = "opencode-go/deepseek-v4-pro";
    let mut env = setup(MODEL_PAID, GoPricing::Paid).await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium", "high"], "medium"),
            (MODEL_ALT, &["medium", "high"], "medium"),
            (MODEL_FREE, &["low"], "low"),
        ],
    )
    .await?;
    env.choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    bind(&env, &env.choice).await?;
    let _started = start(&env, &env.choice).await?;
    let first = submit_with_effort_at(
        &env,
        &env.choice,
        "same-key",
        "same body",
        Some("high"),
        at(10),
    )
    .await?;
    let original_row = command_snapshot(&env.pool, first.command_id).await?;
    let original_binding = read_command(&env.pool, first.command_id)
        .await?
        .expect("original binding");
    let (pending_before, rev_before): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    let input_count_before: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    let command_count_before = command_count(&env.pool, env.seed.conversation_id).await?;
    let stored_before: (String, Vec<u8>, Value) = sqlx::query_as(
        "select operation, request_hash, response from idempotency_keys
          where owner_id=$1 and key=$2",
    )
    .bind(env.seed.owner_id)
    .bind("same-key")
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(pending_before["effort"], serde_json::json!("high"));
    assert_eq!(rev_before, 1);

    // Повтор того же намерения с другим временем получения возвращает прежнюю квитанцию.
    let replay = submit_with_effort_at(
        &env,
        &env.choice,
        "same-key",
        "same body",
        Some("high"),
        at(30),
    )
    .await?;
    assert_eq!(replay, first);
    assert_eq!(
        command_count(&env.pool, env.seed.conversation_id).await?,
        command_count_before
    );
    let inputs_after_replay: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(inputs_after_replay, input_count_before);

    // Другое явное усилие при тех же ключе и тексте — конфликт без записи и без побочных эффектов.
    assert!(matches!(
        submit_with_effort_at(
            &env,
            &env.choice,
            "same-key",
            "same body",
            Some("medium"),
            at(30)
        )
        .await,
        Err(NamedError::ImmutableConflict("idempotency"))
    ));
    let alt_choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_ALT,
        GoPricing::Paid,
    )
    .await?;
    // Та же цена и профиль, другая модель — тоже изменённое неизменяемое намерение.
    assert!(matches!(
        submit_with_effort_at(
            &env,
            &alt_choice,
            "same-key",
            "same body",
            Some("high"),
            at(30)
        )
        .await,
        Err(NamedError::ImmutableConflict("idempotency"))
    ));

    assert_eq!(
        command_count(&env.pool, env.seed.conversation_id).await?,
        command_count_before
    );
    let inputs_after_conflict: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(inputs_after_conflict, input_count_before);
    assert_eq!(
        command_snapshot(&env.pool, first.command_id).await?,
        original_row
    );
    assert_eq!(
        read_command(&env.pool, first.command_id).await?,
        Some(original_binding)
    );
    let (pending_after, rev_after): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(pending_after, pending_before);
    assert_eq!(rev_after, rev_before);
    let stored_after: (String, Vec<u8>, Value) = sqlx::query_as(
        "select operation, request_hash, response from idempotency_keys
          where owner_id=$1 and key=$2",
    )
    .bind(env.seed.owner_id)
    .bind("same-key")
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(stored_after, stored_before);
    Ok(())
}

#[tokio::test]
async fn legacy_named_submit_hash_allows_exact_replay_and_rejects_changed_intent() -> TestResult {
    let mut env = setup(MODEL_PAID, GoPricing::Paid).await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium", "high", "low"], "medium"),
            (MODEL_FREE, &["low"], "low"),
        ],
    )
    .await?;
    env.choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    bind(&env, &env.choice).await?;
    let _started = start(&env, &env.choice).await?;
    let first = submit_with_effort_at(
        &env,
        &env.choice,
        "legacy-key",
        "legacy body",
        Some("high"),
        at(10),
    )
    .await?;
    let legacy_hash = crate::idempotency::request_hash(
        "submit_input",
        &json!({
            "conversation_id": env.seed.conversation_id,
            "content": text("legacy body"),
        }),
    );
    sqlx::query("update idempotency_keys set request_hash=$3 where owner_id=$1 and key=$2")
        .bind(env.seed.owner_id)
        .bind("legacy-key")
        .bind(&legacy_hash)
        .execute(&env.pool)
        .await?;
    let replay = submit_with_effort_at(
        &env,
        &env.choice,
        "legacy-key",
        "legacy body",
        Some("high"),
        at(30),
    )
    .await?;
    assert_eq!(replay, first);
    let stored: (Vec<u8>, Value) = sqlx::query_as(
        "select request_hash, response from idempotency_keys where owner_id=$1 and key=$2",
    )
    .bind(env.seed.owner_id)
    .bind("legacy-key")
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(stored.0, legacy_hash);
    assert_eq!(
        serde_json::from_value::<SubmittedInput>(stored.1.clone())?,
        first
    );
    let commands_before = command_count(&env.pool, env.seed.conversation_id).await?;
    assert!(matches!(
        submit_with_effort_at(
            &env,
            &env.choice,
            "legacy-key",
            "legacy body",
            Some("low"),
            at(30)
        )
        .await,
        Err(NamedError::ImmutableConflict("idempotency"))
    ));
    assert_eq!(
        command_count(&env.pool, env.seed.conversation_id).await?,
        commands_before
    );
    let stored_after: (Vec<u8>, Value) = sqlx::query_as(
        "select request_hash, response from idempotency_keys where owner_id=$1 and key=$2",
    )
    .bind(env.seed.owner_id)
    .bind("legacy-key")
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(stored_after, stored);
    Ok(())
}

#[tokio::test]
async fn rejected_named_switch_clears_pending_and_does_not_retarget_next_input() -> TestResult {
    let mut env = setup(MODEL_PAID, GoPricing::Paid).await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["low"], "low"),
        ],
    )
    .await?;
    env.choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    bind(&env, &env.choice).await?;
    let _started = start(&env, &env.choice).await?;
    let free_choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_FREE,
        GoPricing::Free,
    )
    .await?;
    let switched =
        submit_with_effort(&env, &free_choice, "rejected-switch", "switch", Some("low")).await?;
    let rejected_row_before = command_snapshot(&env.pool, switched.command_id).await?;
    assert_eq!(
        rejected_row_before.1["settings"]["effort"],
        serde_json::json!("low")
    );
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["high"], "high"),
        ],
    )
    .await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Blocked(reasons)
            if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
    ));
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(switched.input_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(state, "rejected");
    assert_eq!(reject_reason.as_deref(), Some("source_revision_changed"));
    assert_eq!(
        command_snapshot(&env.pool, switched.command_id).await?,
        rejected_row_before
    );
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(effort, "medium");
    assert!(pending.get("model").is_none());
    assert!(pending.get("effort").is_none());

    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["low"], "low"),
        ],
    )
    .await?;
    let paid_choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    let next = submit(&env, &paid_choice, "after-rejected-switch", "next").await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. }
            if command_id == next.command_id
    ));
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, next.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(effort, "medium");
    assert!(pending.get("model").is_none());
    assert!(pending.get("effort").is_none());
    assert_eq!(
        command_row(&env.pool, next.command_id)
            .await?
            .payload
            .get("settings"),
        None
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where conversation_id=$1 and state='accepted'",
        )
        .bind(env.seed.conversation_id)
        .fetch_one(&env.pool)
        .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn superseded_named_switch_keeps_later_target_without_applying_old_effort() -> TestResult {
    let mut env = setup(MODEL_PAID, GoPricing::Paid).await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["low", "high"], "low"),
        ],
    )
    .await?;
    env.choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    bind(&env, &env.choice).await?;
    let _started = start(&env, &env.choice).await?;
    let free_choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_FREE,
        GoPricing::Free,
    )
    .await?;
    let superseded =
        submit_with_effort(&env, &free_choice, "superseded-low", "first", Some("low")).await?;
    let superseding = submit_with_effort(
        &env,
        &free_choice,
        "superseding-high",
        "second",
        Some("high"),
    )
    .await?;
    let superseded_row = command_snapshot(&env.pool, superseded.command_id).await?;
    let (pending, rev): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(pending["model"], serde_json::json!(MODEL_FREE));
    assert_eq!(pending["effort"], serde_json::json!("high"));
    assert_eq!(rev, 2);

    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Blocked(reasons)
            if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
    ));
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(superseded.input_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(state, "rejected");
    assert_eq!(reject_reason.as_deref(), Some("source_revision_changed"));
    assert_eq!(
        command_snapshot(&env.pool, superseded.command_id).await?,
        superseded_row
    );
    let (pending, _): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(pending["model"], serde_json::json!(MODEL_FREE));
    assert_eq!(pending["effort"], serde_json::json!("high"));

    let row = command_row(&env.pool, superseding.command_id).await?;
    assert_eq!(row.payload["settings"]["effort"], serde_json::json!("high"));
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. }
            if command_id == superseding.command_id
    ));
    let claimed_row = command_row(&env.pool, superseding.command_id).await?;
    assert!(
        claim_named(&env, &claimed_row, validation_context()).await?,
        "the later bound target must stay claimable after the old command is rejected"
    );
    release_claim(&env.pool, superseding.command_id).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(
            &env.pool,
            superseding.command_id,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_FREE);
    assert_eq!(effort, "high");
    assert!(pending.get("model").is_none());
    assert!(pending.get("effort").is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where conversation_id=$1 and state='rejected'",
        )
        .bind(env.seed.conversation_id)
        .fetch_one(&env.pool)
        .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where conversation_id=$1 and state='accepted'",
        )
        .bind(env.seed.conversation_id)
        .fetch_one(&env.pool)
        .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn stopped_executor_pending_model_switch_restarts_current_binding_and_sends_change_once()
-> TestResult {
    let mut env = setup(MODEL_PAID, GoPricing::Paid).await?;
    declarations_with_efforts(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        &[
            (MODEL_PAID, &["medium"], "medium"),
            (MODEL_FREE, &["low"], "low"),
        ],
    )
    .await?;
    env.choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    bind(&env, &env.choice).await?;
    let first = start(&env, &env.choice).await?;
    stop_execution(&env, first.execution_id).await?;

    let free_choice = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_A,
        MODEL_FREE,
        GoPricing::Free,
    )
    .await?;
    let switched =
        submit_with_effort(&env, &free_choice, "restart-switch", "switch", Some("low")).await?;
    let (pending, rev): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(pending["model"], serde_json::json!(MODEL_FREE));
    assert_eq!(pending["effort"], serde_json::json!("low"));
    assert_eq!(rev, 1);
    let commands_before = command_count(&env.pool, env.seed.conversation_id).await?;
    let executions_before: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    // Прямой старт под ожидаемую целевую модель не создаёт исполнение-сироту.
    assert!(matches!(
        start(&env, &free_choice).await,
        Err(NamedError::ImmutableConflict("pending_model"))
    ));
    assert_eq!(
        command_count(&env.pool, env.seed.conversation_id).await?,
        commands_before
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from executions where conversation_id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?,
        executions_before
    );
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(effort, "medium");
    assert_eq!(pending["model"], serde_json::json!(MODEL_FREE));
    assert_eq!(pending["effort"], serde_json::json!("low"));

    // Остановленный исполнитель перезапускается в текущей привязке; ожидаемая
    // смена модели и усилия остаётся в связанной команде ввода и применяется один раз.
    let restarted = {
        let mut tx = crate::db::begin(&env.pool).await.map_err(NamedError::Db)?;
        let started = match start_execution_in_tx(
            &mut tx,
            env.choice.owner_id,
            env.seed.conversation_id,
            &env.choice,
            Uuid::now_v7(),
            at(10),
            &validation_context(),
        )
        .await
        {
            Ok(started) => started,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error.into());
            }
        };
        tx.commit().await.map_err(NamedError::Db)?;
        started
    };
    assert_eq!(restarted.generation, first.generation + 1);
    let restart_binding = read_execution(&env.pool, restarted.execution_id)
        .await?
        .expect("restart binding");
    assert_eq!(restart_binding.model, MODEL_PAID);
    assert_eq!(restart_binding.pricing, "paid");
    let start_row = command_row(&env.pool, restarted.command_id).await?;
    assert_eq!(start_row.kind, "go_start");
    assert_eq!(start_row.payload["model"], serde_json::json!(MODEL_PAID));
    assert_eq!(start_row.payload["effort"], serde_json::json!("medium"));
    let start_binding = read_command(&env.pool, restarted.command_id)
        .await?
        .expect("start command binding");
    assert_eq!(start_binding.kind, "go_start");
    assert_eq!(start_binding.model, MODEL_PAID);
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(effort, "medium");
    assert_eq!(pending["model"], serde_json::json!(MODEL_FREE));
    assert_eq!(pending["effort"], serde_json::json!("low"));
    assert!(
        claim_named(&env, &start_row, validation_context()).await?,
        "go_start must remain claimable in the current binding"
    );
    release_claim(&env.pool, restarted.command_id).await?;
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        crate::executions::set_state(
            &env.pool,
            restarted.execution_id,
            state,
            None,
            Uuid::now_v7(),
        )
        .await
        .map_err(|error| NamedError::Db(sqlx::Error::InvalidArgument(error.to_string())))?;
    }
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}'
          where id=$1 and kind='go_start' and delivery_state<>'completed'",
    )
    .bind(restarted.command_id)
    .execute(&env.pool)
    .await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, execution_id, .. }
            if command_id == switched.command_id && execution_id == restarted.execution_id
    ));
    let switched_row = command_row(&env.pool, switched.command_id).await?;
    assert_eq!(
        switched_row.payload["settings"]["model"],
        serde_json::json!(MODEL_FREE)
    );
    assert_eq!(
        switched_row.payload["settings"]["effort"],
        serde_json::json!("low")
    );
    assert!(
        claim_named(&env, &switched_row, validation_context()).await?,
        "the pending bound model/effort change must be claimable exactly once"
    );
    release_claim(&env.pool, switched.command_id).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, switched.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(model, MODEL_FREE);
    assert_eq!(effort, "low");
    assert!(pending.get("model").is_none());
    assert!(pending.get("effort").is_none());
    let old_binding = read_execution(&env.pool, first.execution_id)
        .await?
        .expect("old execution binding");
    assert_eq!(old_binding.model, MODEL_PAID);
    assert_eq!(old_binding.pricing, "paid");
    let new_binding = read_execution(&env.pool, restarted.execution_id)
        .await?
        .expect("restarted execution binding");
    assert_eq!(new_binding.model, MODEL_PAID);
    assert_eq!(new_binding.pricing, "paid");
    let switched_binding = read_command(&env.pool, switched.command_id)
        .await?
        .expect("switch binding");
    assert_eq!(switched_binding.model, MODEL_FREE);
    assert_eq!(switched_binding.pricing, "free");
    assert_eq!(switched_binding.execution_id, Some(restarted.execution_id));
    assert_eq!(command_count(&env.pool, env.seed.conversation_id).await?, 3);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from executions where conversation_id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?,
        2
    );
    let mut tx = crate::db::begin(&env.pool).await?;
    let (continuation, _) = continuation_choice_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        &validation_context(),
    )
    .await?;
    tx.rollback().await?;
    assert_eq!(continuation.model, MODEL_FREE);
    assert_eq!(continuation.pricing, GoPricing::Free);
    Ok(())
}

#[tokio::test]
async fn durable_retry_keeps_original_binding_and_refuses_retarget() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "retry", "hello").await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. } if command_id == first.command_id
    ));
    let original = read_command(&env.pool, first.command_id)
        .await?
        .expect("original binding");
    // Явный отзыв до передачи возвращает ввод в очередь; тот же command_id и привязка
    // переживают повтор с большим номером попытки без изменения цели.
    assert_eq!(
        apply_input_receipt(
            &env.pool,
            first.command_id,
            1,
            InputReceipt::Withdrawn,
            Uuid::now_v7()
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::Queued
        }
    );
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("assigned".into(), None))
    );
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 2, execution_id, .. }
            if command_id == first.command_id && execution_id == a.execution_id
    ));
    assert_eq!(
        read_command(&env.pool, first.command_id).await?,
        Some(original.clone())
    );
    // Тот же command_id нельзя перенацелить на новое исполнение даже с большей попыткой.
    apply_input_receipt(
        &env.pool,
        first.command_id,
        2,
        InputReceipt::Withdrawn,
        Uuid::now_v7(),
    )
    .await?;
    stop_execution(&env, a.execution_id).await?;
    let b = start(&env, &env.choice).await?;
    assert_ne!(a.execution_id, b.execution_id);
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Blocked(reasons) if reasons.contains(&BlockReason::NamedBinding("immutable_conflict"))
    ));
    let input: (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(first.input_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(
        input,
        (
            "rejected".into(),
            Some("immutable_assignment_conflict".into())
        )
    );
    let intact = read_command(&env.pool, first.command_id)
        .await?
        .expect("intact binding");
    assert_eq!(intact, original);
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("cancelled".into(), None))
    );
    // Новый ручной ввод после смены исполнения получает новую команду и новую цель.
    let second = submit(&env, &env.choice, "after-retarget", "fresh").await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, execution_id, .. }
            if command_id == second.command_id && execution_id == b.execution_id
    ));
    Ok(())
}

async fn complete_paid_turn(env: &Env, command: Uuid) -> TestResult {
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, command, 1, receipt, Uuid::now_v7()).await?;
    }
    let execution_id: Uuid = sqlx::query_scalar("select execution_id from commands where id=$1")
        .bind(command)
        .fetch_one(&env.pool)
        .await?;
    apply_run_finished(&env.pool, execution_id, command, Uuid::now_v7()).await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    quota_turns::complete_turn_in_tx(&mut tx, env.seed.owner_id, command, at(11)).await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn rotation_requires_safe_state_and_keeps_stable_chat_identity() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "turn", "hello").await?;
    dispatch_named(&env).await?;
    complete_paid_turn(&env, first.command_id).await?;

    declarations(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_B,
        &[MODEL_PAID, MODEL_FREE],
    )
    .await?;
    publish_snapshot(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_B,
    )
    .await?;
    let rotated = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_B,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    assert!(rotated.account_revision > env.choice.account_revision);
    // Живое старое исполнение закрывает ротацию этого чата.
    assert!(matches!(
        start(&env, &rotated).await,
        Err(NamedError::RotationBlocked("old_execution_live"))
    ));
    stop_execution(&env, a.execution_id).await?;
    let b = start(&env, &rotated).await?;
    let chat = read_chat(&env.pool, env.seed.conversation_id)
        .await?
        .expect("chat");
    assert_eq!(chat.machine_id, env.seed.machine_id);
    assert_eq!(chat.harness, "opencode");
    assert_eq!(chat.account, ACCOUNT);
    assert_eq!(chat.profile_id, PROFILE);
    assert_eq!(chat.current_binding_revision, REV_B);
    let ex = read_execution(&env.pool, b.execution_id)
        .await?
        .expect("execution b");
    assert_eq!(ex.binding_revision, REV_B);
    let old = read_execution(&env.pool, a.execution_id)
        .await?
        .expect("execution a");
    assert_eq!(old.binding_revision, REV_A);
    // Отозванная ревизия не оживает даже при попытке старого выбора.
    assert!(matches!(
        start(&env, &env.choice).await,
        Err(NamedError::DeclarationChanged(_))
    ));
    Ok(())
}

#[tokio::test]
async fn rotation_with_pending_old_command_is_refused() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "pending-old", "hello").await?;
    declarations(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_B,
        &[MODEL_PAID, MODEL_FREE],
    )
    .await?;
    publish_snapshot(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_B,
    )
    .await?;
    let rotated = choice_for(
        &env.pool,
        &env.seed,
        PROFILE,
        REV_B,
        MODEL_PAID,
        GoPricing::Paid,
    )
    .await?;
    stop_execution(&env, a.execution_id).await?;
    assert!(matches!(
        start(&env, &rotated).await,
        Err(NamedError::RotationBlocked("old_revision_pending"))
    ));
    let still = read_command(&env.pool, first.command_id)
        .await?
        .expect("old binding");
    assert_eq!(still.binding_revision, REV_A);
    Ok(())
}

#[tokio::test]
async fn receipts_track_transmission_rejection_cancellation_and_uncertain_replay() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "first", "hello").await?;
    dispatch_named(&env).await?;
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::Stored,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("assigned".into(), None))
    );
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("active".into(), None))
    );
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        slot(&env.pool, env.seed.conversation_id).await?,
        RunSlot::Running {
            input_id: first.input_id
        }
    );
    // Повтор и старая попытка не двигают состояние и не создают новую команду.
    let before = command_count(&env.pool, env.seed.conversation_id).await?;
    assert_eq!(
        apply_input_receipt(
            &env.pool,
            first.command_id,
            1,
            InputReceipt::TransmissionStarted,
            Uuid::now_v7()
        )
        .await?,
        ApplyOutcome::Ignored(crate::delivery::receipts::Ignored::NotMonotonic)
    );
    assert_eq!(
        apply_input_receipt(
            &env.pool,
            first.command_id,
            0,
            InputReceipt::Accepted,
            Uuid::now_v7()
        )
        .await?,
        ApplyOutcome::Ignored(crate::delivery::receipts::Ignored::StaleAttempt)
    );
    assert_eq!(
        command_count(&env.pool, env.seed.conversation_id).await?,
        before
    );

    // #421 завершает ход по устойчивому ID команды; повтор факта не двигает счётчик.
    apply_run_finished(&env.pool, a.execution_id, first.command_id, Uuid::now_v7()).await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let first_completion =
        quota_turns::complete_turn_in_tx(&mut tx, env.seed.owner_id, first.command_id, at(11))
            .await?;
    assert!(matches!(
        first_completion,
        TurnCompletion::Completed {
            advanced_completion: true,
            completion_seq: Some(1),
            ..
        }
    ));
    tx.commit().await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let replay =
        quota_turns::complete_turn_in_tx(&mut tx, env.seed.owner_id, first.command_id, at(12))
            .await?;
    assert!(matches!(replay, TurnCompletion::Replayed { .. }));
    tx.commit().await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("completed".into(), Some(1)))
    );

    // Неясная передача не повторяется: слот свободен, но пауза и отсутствие новой попытки.
    let second = submit(&env, &env.choice, "second", "maybe").await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. } if command_id == second.command_id
    ));
    apply_input_receipt(
        &env.pool,
        second.command_id,
        1,
        InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, second.command_id).await?,
        Some(("active".into(), None))
    );
    apply_input_receipt(
        &env.pool,
        second.command_id,
        1,
        InputReceipt::AcceptanceUndetermined,
        Uuid::now_v7(),
    )
    .await?;
    let uncertain: (String, String) = sqlx::query_as(
        "select i.state, q.pause_reasons->0->>'reason' from inputs i join queue_state q on q.conversation_id=i.conversation_id where i.id=$1",
    )
    .bind(second.input_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(
        uncertain,
        (
            "acceptance_unconfirmed".into(),
            "unconfirmed_delivery".into()
        )
    );
    assert_eq!(
        assignment_state(&env.pool, second.command_id).await?,
        Some(("uncertain".into(), None))
    );
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Blocked(_)
    ));
    let attempt: i32 = sqlx::query_scalar("select dispatch_attempt from commands where id=$1")
        .bind(second.command_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(attempt, 1);
    // Позднее доказательство приёма снимает паузу без второго ввода; ход завершится один раз.
    assert_eq!(
        apply_input_receipt(
            &env.pool,
            second.command_id,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7()
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::Accepted
        }
    );
    let (input_state, pause): (String, Option<String>) = sqlx::query_as(
        "select i.state, q.pause_reasons->0->>'reason' from inputs i join queue_state q on q.conversation_id=i.conversation_id where i.id=$1",
    )
    .bind(second.input_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(input_state, "accepted");
    assert_eq!(pause, None);
    assert_eq!(
        attachment_and_command_count(&env.pool, env.seed.conversation_id).await?,
        3
    );
    Ok(())
}

async fn slot(pool: &PgPool, conversation: Uuid) -> Result<RunSlot, sqlx::Error> {
    let (name, id, attempt): (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot, run_slot_input_id, run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await?;
    RunSlot::from_columns(&name, id, attempt).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

async fn attachment_and_command_count(
    pool: &PgPool,
    conversation: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
}

#[tokio::test]
async fn rejection_and_cancel_before_transmission_remove_assignment_without_completion()
-> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "reject", "hello").await?;
    dispatch_named(&env).await?;
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::RejectedBeforeTransmission {
            reason: "resource_limit".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("cancelled".into(), None))
    );
    let completion_seq: i64 = sqlx::query_scalar(
        "select completion_seq from go_usage_poll_state where owner_id=$1 and account=$2",
    )
    .bind(env.seed.owner_id)
    .bind(ACCOUNT)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(completion_seq, 0);

    // Отзыв возвращает в очередь; отмена до передачи снимает назначение без completed.
    let second = submit(&env, &env.choice, "withdraw", "again").await?;
    dispatch_named(&env).await?;
    apply_input_receipt(
        &env.pool,
        second.command_id,
        1,
        InputReceipt::Withdrawn,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, second.command_id).await?,
        Some(("assigned".into(), None))
    );
    crate::delivery::control::cancel_input(
        &env.pool,
        env.seed.owner_id,
        second.input_id,
        "cancel-named",
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, second.command_id).await?,
        Some(("cancelled".into(), None))
    );
    let command: (String, String) =
        sqlx::query_as("select delivery_state, last_status from commands where id=$1")
            .bind(second.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(command.0, "completed");
    Ok(())
}

#[tokio::test]
async fn steer_live_continuation_uses_go_steer_and_never_second_turn() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "running", "hello").await?;
    dispatch_named(&env).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, first.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    let second = submit(&env, &env.choice, "queued", CANARY).await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let steer_id = steer_input_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        second.input_id,
        &env.choice,
        Uuid::now_v7(),
        at(10),
        &validation_context(),
    )
    .await?;
    tx.commit().await?;
    let row = command_row(&env.pool, steer_id).await?;
    assert_eq!(row.kind, "go_steer");
    assert_eq!(row.dispatch_attempt, 1);
    let binding = read_command(&env.pool, steer_id)
        .await?
        .expect("steer binding");
    assert_eq!(binding.kind, "go_steer");
    assert_eq!(binding.execution_id, Some(a.execution_id));
    let (old_registry, _old) = registry_with(env.seed.machine_id, &["pilot_v1"]);
    assert!(matches!(
        outbox::to_proto_for_session(&row, &old_registry),
        Err(OutboxError::CapabilityMissing)
    ));
    let (good_registry, _good) =
        registry_with(env.seed.machine_id, &["pilot_v1", "go_execution_v1"]);
    let proto = outbox::to_proto_for_session(&row, &good_registry)?;
    let Some(proto_command::Kind::GoSteer(go)) = &proto.kind else {
        panic!("expected GoSteer");
    };
    assert_eq!(go.binding.as_ref().expect("binding").model, MODEL_PAID);
    assert_eq!(
        go.steer
            .as_ref()
            .expect("steer")
            .expected_running_command_id,
        first.command_id.to_string()
    );
    // Вливание идёт в чужой живой ход: второй ход и второе назначение не появляются.
    apply_input_receipt(
        &env.pool,
        steer_id,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    let second_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(second.input_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(second_state, "accepted");
    assert_eq!(
        slot(&env.pool, env.seed.conversation_id).await?,
        RunSlot::Running {
            input_id: first.input_id
        }
    );
    assert_eq!(assignment_state(&env.pool, second.command_id).await?, None);
    let workload = {
        let mut conn = env.pool.acquire().await?;
        quota_turns::turn_workload_in_tx(
            &mut conn,
            env.seed.owner_id,
            &QuotaPair::new(GO_SUBSCRIPTION, ACCOUNT)?,
        )
        .await?
    };
    assert_eq!(workload.active_paid, 1);
    Ok(())
}

#[tokio::test]
async fn steer_after_accepted_model_switch_uses_effective_tariff_and_never_retargets() -> TestResult
{
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "switch-first", "hello").await?;
    dispatch_named(&env).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, first.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    apply_run_finished(
        &env.pool,
        started.execution_id,
        first.command_id,
        Uuid::now_v7(),
    )
    .await?;
    {
        let mut tx = crate::db::begin(&env.pool).await?;
        quota_turns::complete_turn_in_tx(&mut tx, env.seed.owner_id, first.command_id, at(11))
            .await?;
        tx.commit().await?;
    }

    let mut free_choice = env.choice.clone();
    free_choice.model = MODEL_FREE.into();
    free_choice.pricing = GoPricing::Free;
    let switched = submit(&env, &free_choice, "switch-free", CANARY).await?;
    let binding = read_command(&env.pool, switched.command_id)
        .await?
        .expect("switch command binding");
    assert_eq!(binding.model, MODEL_FREE);
    assert_eq!(binding.pricing, "free");
    dispatch_named(&env).await?;
    let (pending_model,): (serde_json::Value,) =
        sqlx::query_as("select pending_settings->'model' from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(pending_model, serde_json::json!(MODEL_FREE));
    for receipt in [InputReceipt::Stored, InputReceipt::TransmissionStarted] {
        apply_input_receipt(&env.pool, switched.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    // До принятия действующая модель и цена остаются стартовыми, вливание не
    // проходит по новой цене.
    let queued = submit(&env, &free_choice, "steer-target", "queued").await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let early = steer_input_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        queued.input_id,
        &env.choice,
        Uuid::now_v7(),
        at(10),
        &validation_context(),
    )
    .await;
    assert!(matches!(early, Err(NamedError::ImmutableConflict(_))));
    tx.rollback().await?;

    apply_input_receipt(
        &env.pool,
        switched.command_id,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    let (effective_model, pending): (String, serde_json::Value) =
        sqlx::query_as("select model, pending_settings from conversations where id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(effective_model, MODEL_FREE);
    assert!(pending.get("model").is_none());
    // Стартовая строка исполнения и его неизменяемая личность не переписаны.
    let execution = read_execution(&env.pool, started.execution_id)
        .await?
        .expect("start binding");
    assert_eq!(execution.model, MODEL_PAID);
    assert_eq!(execution.pricing, "paid");
    assert_eq!(execution.account, ACCOUNT);

    let steer_id = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let id = steer_input_in_tx(
            &mut tx,
            env.seed.owner_id,
            env.seed.conversation_id,
            queued.input_id,
            &free_choice,
            Uuid::now_v7(),
            at(10),
            &validation_context(),
        )
        .await?;
        tx.commit().await?;
        id
    };
    let steer_binding = read_command(&env.pool, steer_id)
        .await?
        .expect("steer binding");
    assert_eq!(steer_binding.kind, "go_steer");
    assert_eq!(steer_binding.model, MODEL_FREE);
    assert_eq!(steer_binding.pricing, "free");
    let row = command_row(&env.pool, steer_id).await?;
    assert!(
        claim_named(&env, &row, validation_context()).await?,
        "steer on the accepted effective tariff must be claimable"
    );
    // Повторное вливание по старой цене — перенацеливание, а не вливание.
    let mut paid_choice = env.choice.clone();
    paid_choice.model = MODEL_PAID.into();
    paid_choice.pricing = GoPricing::Paid;
    let mut tx = crate::db::begin(&env.pool).await?;
    let retarget = steer_input_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        queued.input_id,
        &paid_choice,
        Uuid::now_v7(),
        at(10),
        &validation_context(),
    )
    .await;
    assert!(matches!(
        retarget,
        Err(NamedError::ImmutableConflict("steer_binding"))
    ));
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn immutable_conflict_response_does_not_overwrite_original_and_idempotency_replays()
-> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "same-key", "first body").await?;
    let replay = submit(&env, &env.choice, "same-key", "first body").await?;
    assert_eq!(replay, first);
    assert!(matches!(
        submit(&env, &env.choice, "same-key", "different body").await,
        Err(NamedError::ImmutableConflict("idempotency"))
    ));
    dispatch_named(&env).await?;
    let original = read_command(&env.pool, first.command_id)
        .await?
        .expect("binding");
    // Неизменяемые строки защищены схемой: попытка переписать назначение отклоняется.
    let update = sqlx::query("update go_command_bindings set model=$2 where command_id=$1")
        .bind(first.command_id)
        .bind(MODEL_FREE)
        .execute(&env.pool)
        .await;
    assert!(update.is_err());
    let retarget = sqlx::query(
        "update go_command_bindings set execution_id=gen_random_uuid() where command_id=$1",
    )
    .bind(first.command_id)
    .execute(&env.pool)
    .await;
    assert!(retarget.is_err());
    assert_eq!(
        read_command(&env.pool, first.command_id).await?,
        Some(original)
    );
    // Попытка создать второе исполнение поверх живого не переписывает исходный старт.
    assert!(matches!(
        start(&env, &env.choice).await,
        Err(NamedError::Execution(crate::executions::ExecutionError::AlreadyLive { execution_id }))
            if execution_id == a.execution_id
    ));
    Ok(())
}

async fn wait_backends_blocked(pool: &PgPool, holder: i32) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname=current_database() and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder)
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
    .map_err(|_| "dispatch never blocked on queue".to_owned())?
}

async fn queue_locked_nowait(pool: &PgPool, conversation: Uuid) -> Result<bool, String> {
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    match sqlx::query(
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
    )
    .bind(conversation)
    .fetch_optional(&mut *conn)
    .await
    {
        Ok(_) => Ok(false),
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => Ok(true),
        Err(error) => Err(error.to_string()),
    }
}

#[tokio::test]
async fn concurrent_named_dispatch_serializes_on_queue_with_pg_barriers() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "race", "hello").await?;

    let mut holder = crate::db::begin(&env.pool).await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(env.seed.conversation_id)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pool = env.pool.clone();
    let conversation = env.seed.conversation_id;
    let task = tokio::spawn(async move {
        crate::delivery::dispatch::dispatch_next_with_named_context(
            &pool,
            conversation,
            gate(),
            Some(validation_context()),
            Uuid::now_v7(),
        )
        .await
    });
    if let Err(error) = wait_backends_blocked(&env.pool, holder_pid).await {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err(error.into());
    }
    if !queue_locked_nowait(&env.pool, env.seed.conversation_id).await? {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("queue was not held against NOWAIT".into());
    }
    holder.commit().await?;
    let outcome = task.await.map_err(|error| error.to_string())??;
    assert!(matches!(
        outcome,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. } if command_id == first.command_id
    ));

    // Второй одновременный диспетчер видит уже занятый слот и не дублирует попытку.
    let second = submit(&env, &env.choice, "next", "second").await?;
    let pool1 = env.pool.clone();
    let pool2 = env.pool.clone();
    let conversation = env.seed.conversation_id;
    let (one, two) = tokio::join!(
        tokio::spawn(async move {
            crate::delivery::dispatch::dispatch_next_with_named_context(
                &pool1,
                conversation,
                gate(),
                Some(validation_context()),
                Uuid::now_v7(),
            )
            .await
        }),
        tokio::spawn(async move {
            crate::delivery::dispatch::dispatch_next_with_named_context(
                &pool2,
                conversation,
                gate(),
                Some(validation_context()),
                Uuid::now_v7(),
            )
            .await
        })
    );
    let one = one.map_err(|error| error.to_string())??;
    let two = two.map_err(|error| error.to_string())??;
    assert!(
        matches!(one, DispatchOutcome::Blocked(_)) || matches!(two, DispatchOutcome::Blocked(_)),
        "both concurrent dispatchers must not dispatch past the occupied slot: {one:?} {two:?}"
    );
    let attempt: i32 = sqlx::query_scalar("select dispatch_attempt from commands where id=$1")
        .bind(second.command_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(attempt, 0);
    Ok(())
}

#[tokio::test]
async fn named_start_does_not_require_legacy_owner_provider_row() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    sqlx::query("delete from provider_limits where provider='opencode' and account='owner'")
        .execute(&env.pool)
        .await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let binding = read_execution(&env.pool, started.execution_id)
        .await?
        .expect("named execution binding");
    assert_eq!(binding.account, ACCOUNT);
    assert_eq!(binding.model, MODEL_PAID);
    Ok(())
}

#[tokio::test]
async fn conflicting_second_source_and_legacy_assignment_block_this_pair() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    let other_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other-machine')")
        .bind(other_machine)
        .bind(env.seed.owner_id)
        .execute(&env.pool)
        .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         values($1,$2,$3,$4,'ready',$5,$6,$7)",
    )
    .bind(other_machine)
    .bind(ACCOUNT)
    .bind(PROFILE)
    .bind(REV_A)
    .bind(env.choice.account_revision)
    .bind(CONNECTION)
    .bind(RESTORE)
    .execute(&env.pool)
    .await?;
    assert!(
        bind(&env, &env.choice).await.is_err(),
        "second source of the same pair must block the pair"
    );
    sqlx::query("delete from go_profile_sources where machine_id=$1")
        .bind(other_machine)
        .execute(&env.pool)
        .await?;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','opencode',$2)",
    )
    .bind(other_machine)
    .bind(ACCOUNT)
    .execute(&env.pool)
    .await?;
    assert!(
        bind(&env, &env.choice).await.is_err(),
        "conflicting legacy assignment on another machine must block the pair"
    );
    Ok(())
}

#[tokio::test]
async fn late_receipt_never_repairs_missing_turn_assignment() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "missing-assignment", "hello").await?;
    dispatch_named(&env).await?;
    sqlx::query("delete from quota_turn_assignments where turn_id=$1")
        .bind(first.command_id)
        .execute(&env.pool)
        .await?;
    let result = apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await;
    assert!(
        result.is_err(),
        "late receipt must not synthesize an assignment"
    );
    assert_eq!(assignment_state(&env.pool, first.command_id).await?, None);
    Ok(())
}

#[tokio::test]
async fn receipt_locks_pair_before_queue_with_pg_barrier() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "pair-floor", "hello").await?;
    dispatch_named(&env).await?;

    let mut holder = crate::db::begin(&env.pool).await?;
    go_usage::lock_poll_pair_in_tx(&mut holder, env.seed.owner_id, ACCOUNT).await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pool = env.pool.clone();
    let command = first.command_id;
    let task = tokio::spawn(async move {
        apply_input_receipt(
            &pool,
            command,
            1,
            InputReceipt::TransmissionStarted,
            Uuid::now_v7(),
        )
        .await
    });
    let blocked = tokio::time::timeout(
        Duration::from_secs(2),
        wait_backends_blocked(&env.pool, holder_pid),
    )
    .await;
    if !matches!(blocked, Ok(Ok(()))) {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("receipt did not wait for the pair lock before the queue".into());
    }
    if queue_locked_nowait(&env.pool, env.seed.conversation_id).await? {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("receipt took the queue while still waiting for the pair".into());
    }
    holder.commit().await?;
    task.await.map_err(|error| error.to_string())??;
    Ok(())
}

#[tokio::test]
async fn outbox_claim_blocks_named_command_after_declaration_change() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "stale-send", "hello").await?;
    dispatch_named(&env).await?;
    let row = command_row(&env.pool, first.command_id).await?;
    declarations(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_B,
        &[MODEL_PAID, MODEL_FREE],
    )
    .await?;
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    assert!(
        outbox::claim_for_send_with_capabilities(&env.pool, &row, &capabilities)
            .await?
            .is_none(),
        "outbox must re-check named eligibility before send"
    );
    let claimed: Option<DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(first.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(claimed, None);
    Ok(())
}

const CONNECTION_B: Uuid = Uuid::from_u128(0x4570_0000_0000_7000_8000_0000_0000_0006);

struct DenyAuthority;

impl NamedAuthority for DenyAuthority {
    fn authorize<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _conversation_id: Uuid,
        _choice: &'a AuthorizedGoChoice,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NamedError>> + Send + 'a>>
    {
        Box::pin(async { Err(NamedError::PolicyDenied("revoked")) })
    }

    fn resolve_price<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _owner_id: Uuid,
        model: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<GoPricing, NamedError>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(if model.ends_with("-free") {
                GoPricing::Free
            } else {
                GoPricing::Paid
            })
        })
    }
}

async fn bind_with_context(
    env: &Env,
    choice: &AuthorizedGoChoice,
    context: &NamedValidationContext,
) -> Result<NamedChatBinding, NamedError> {
    let mut tx = crate::db::begin(&env.pool).await.map_err(NamedError::Db)?;
    let binding = match bind_chat_in_tx(
        &mut tx,
        choice.owner_id,
        env.seed.conversation_id,
        choice,
        at(10),
        context,
    )
    .await
    {
        Ok(binding) => binding,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(error);
        }
    };
    tx.commit().await.map_err(NamedError::Db)?;
    Ok(binding)
}

#[tokio::test]
async fn current_connection_restore_strict_freshness_and_closed_authority_fail_closed() -> TestResult
{
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    let strict = validation_context_with_stale(Duration::from_secs(5));
    assert!(matches!(
        bind_with_context(&env, &env.choice, &strict).await,
        Err(NamedError::QuotaUnavailable(_))
    ));
    let wrong_connection = NamedValidationContext::with_authority(
        Uuid::now_v7(),
        RESTORE,
        Duration::from_secs(300),
        std::sync::Arc::new(TestAuthority),
    );
    assert!(matches!(
        bind_with_context(&env, &env.choice, &wrong_connection).await,
        Err(NamedError::DeclarationMissing)
    ));
    let wrong_restore = NamedValidationContext::with_authority(
        CONNECTION,
        Uuid::now_v7(),
        Duration::from_secs(300),
        std::sync::Arc::new(TestAuthority),
    );
    assert!(matches!(
        bind_with_context(&env, &env.choice, &wrong_restore).await,
        Err(NamedError::DeclarationMissing)
    ));
    let closed = NamedValidationContext::closed(CONNECTION, RESTORE, Duration::from_secs(300));
    assert!(matches!(
        bind_with_context(&env, &env.choice, &closed).await,
        Err(NamedError::PricingUnavailable)
    ));
    let denied = NamedValidationContext::with_authority(
        CONNECTION,
        RESTORE,
        Duration::from_secs(300),
        std::sync::Arc::new(DenyAuthority),
    );
    assert!(matches!(
        bind_with_context(&env, &env.choice, &denied).await,
        Err(NamedError::PolicyDenied("revoked"))
    ));
    sqlx::query(
        "update quota_pair_lifecycle set polling_machine_id=gen_random_uuid()
          where owner_id=$1 and account=$2",
    )
    .bind(env.seed.owner_id)
    .bind(ACCOUNT)
    .execute(&env.pool)
    .await?;
    assert!(matches!(
        bind(&env, &env.choice).await,
        Err(NamedError::PairConflict("polling_machine"))
    ));
    Ok(())
}

async fn release_claim(pool: &PgPool, command_id: Uuid) -> TestResult {
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(command_id)
        .execute(pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn outbox_revalidation_rechecks_freshness_revocation_reconnect_and_physical_model()
-> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "recheck-send", "hello").await?;
    dispatch_named(&env).await?;
    let row = command_row(&env.pool, first.command_id).await?;
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];

    // Свежий снимок и действующая пара пропускают выдачу; более строгая свежесть — нет.
    assert!(
        outbox::claim_for_send_for_named_context(
            &env.pool,
            &row,
            &capabilities,
            validation_context(),
        )
        .await?
        .is_some()
    );
    release_claim(&env.pool, first.command_id).await?;
    assert!(
        outbox::claim_for_send_for_named_context(
            &env.pool,
            &row,
            &capabilities,
            validation_context_with_stale(Duration::from_secs(30)),
        )
        .await?
        .is_none()
    );

    // Физическая модель разговора должна совпадать с неизменяемой привязкой команды.
    sqlx::query("update conversations set model=$2 where id=$1")
        .bind(env.seed.conversation_id)
        .bind(MODEL_FREE)
        .execute(&env.pool)
        .await?;
    assert!(
        outbox::claim_for_send_for_named_context(
            &env.pool,
            &row,
            &capabilities,
            validation_context(),
        )
        .await?
        .is_none()
    );
    sqlx::query("update conversations set model=$2 where id=$1")
        .bind(env.seed.conversation_id)
        .bind(MODEL_PAID)
        .execute(&env.pool)
        .await?;

    // Отзыв пары между постановкой и отправкой не пропускает команду.
    sqlx::query("delete from quota_pair_lifecycle where owner_id=$1 and account=$2")
        .bind(env.seed.owner_id)
        .bind(ACCOUNT)
        .execute(&env.pool)
        .await?;
    assert!(
        outbox::claim_for_send_for_named_context(
            &env.pool,
            &row,
            &capabilities,
            validation_context(),
        )
        .await?
        .is_none()
    );
    let claimed: Option<DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(first.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(claimed, None);
    mark_named(&env.pool, env.seed.owner_id, env.seed.machine_id).await?;
    assert!(
        outbox::claim_for_send_for_named_context(
            &env.pool,
            &row,
            &capabilities,
            validation_context(),
        )
        .await?
        .is_some()
    );
    release_claim(&env.pool, first.command_id).await?;

    // Переподключение: объявление старого соединения больше не действительно, а
    // снимок нового соединения проходит только с новым доверенным контекстом.
    declarations_on(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        CONNECTION_B,
        PROFILE,
        REV_A,
        &[MODEL_PAID, MODEL_FREE],
    )
    .await?;
    assert!(
        outbox::claim_for_send_for_named_context(
            &env.pool,
            &row,
            &capabilities,
            validation_context(),
        )
        .await?
        .is_none()
    );
    publish_snapshot_on(
        &env.pool,
        env.seed.owner_id,
        env.seed.machine_id,
        PROFILE,
        REV_A,
        CONNECTION_B,
    )
    .await?;
    let new_connection = NamedValidationContext::with_authority(
        CONNECTION_B,
        RESTORE,
        Duration::from_secs(300),
        std::sync::Arc::new(TestAuthority),
    );
    assert!(
        outbox::claim_for_send_for_named_context(&env.pool, &row, &capabilities, new_connection)
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn cancel_input_locks_pair_before_queue_with_pg_barrier() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "cancel-prelock", "hello").await?;

    let mut holder = crate::db::begin(&env.pool).await?;
    go_usage::lock_poll_pair_in_tx(&mut holder, env.seed.owner_id, ACCOUNT).await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pool = env.pool.clone();
    let owner = env.seed.owner_id;
    let input = first.input_id;
    let task = tokio::spawn(async move {
        crate::delivery::control::cancel_input(
            &pool,
            owner,
            input,
            "cancel-prelock-key",
            Uuid::now_v7(),
        )
        .await
    });
    let blocked = tokio::time::timeout(
        Duration::from_secs(2),
        wait_backends_blocked(&env.pool, holder_pid),
    )
    .await;
    if !matches!(blocked, Ok(Ok(()))) {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("cancel did not wait for the pair lock before the queue".into());
    }
    if queue_locked_nowait(&env.pool, env.seed.conversation_id).await? {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("cancel took the queue while still waiting for the pair".into());
    }
    holder.commit().await?;
    let outcome = task.await.map_err(|error| error.to_string())??;
    assert_eq!(outcome, crate::delivery::control::CancelOutcome::Cancelled);
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(first.input_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(state, "cancelled");
    Ok(())
}

#[tokio::test]
async fn outbox_claim_receipts_and_uncertain_recovery_preserve_turn_accounting() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "outbox-receipt", "hello").await?;
    dispatch_named(&env).await?;
    let row = command_row(&env.pool, first.command_id).await?;
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    assert!(
        outbox::claim_for_send_for_named_context(
            &env.pool,
            &row,
            &capabilities,
            validation_context(),
        )
        .await?
        .is_some()
    );
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::Stored,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("assigned".into(), None))
    );
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("active".into(), None))
    );
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::AcceptanceUndetermined,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("uncertain".into(), None))
    );
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    apply_run_finished(&env.pool, _a.execution_id, first.command_id, Uuid::now_v7()).await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let completion =
        quota_turns::complete_turn_in_tx(&mut tx, env.seed.owner_id, first.command_id, at(11))
            .await?;
    assert!(matches!(
        completion,
        TurnCompletion::Completed {
            advanced_completion: true,
            completion_seq: Some(1),
            ..
        }
    ));
    tx.commit().await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("completed".into(), Some(1)))
    );
    let workload = {
        let mut conn = env.pool.acquire().await?;
        quota_turns::turn_workload_in_tx(
            &mut conn,
            env.seed.owner_id,
            &QuotaPair::new(GO_SUBSCRIPTION, ACCOUNT)?,
        )
        .await?
    };
    assert_eq!(workload.active_paid, 0);
    assert_eq!(workload.awaiting_reflection_paid, 1);

    // Доказанный отказ до передачи снимает второе назначение без нового completion_seq.
    let second = submit(&env, &env.choice, "outbox-no-send", "again").await?;
    dispatch_named(&env).await?;
    apply_input_receipt(
        &env.pool,
        second.command_id,
        1,
        InputReceipt::RejectedBeforeTransmission {
            reason: "resource_limit".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, second.command_id).await?,
        Some(("cancelled".into(), None))
    );
    let completion_seq: i64 = sqlx::query_scalar(
        "select completion_seq from go_usage_poll_state where owner_id=$1 and account=$2",
    )
    .bind(env.seed.owner_id)
    .bind(ACCOUNT)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(completion_seq, 1);
    let workload = {
        let mut conn = env.pool.acquire().await?;
        quota_turns::turn_workload_in_tx(
            &mut conn,
            env.seed.owner_id,
            &QuotaPair::new(GO_SUBSCRIPTION, ACCOUNT)?,
        )
        .await?
    };
    assert_eq!(workload.active_paid, 0);
    assert_eq!(workload.awaiting_reflection_paid, 1);
    Ok(())
}

#[tokio::test]
async fn conflicting_receipt_transition_is_rejected_not_ignored() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "conflict-transition", "hello").await?;
    dispatch_named(&env).await?;
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::RejectedBeforeTransmission {
            reason: "resource_limit".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("cancelled".into(), None))
    );
    let mut tx = crate::db::begin(&env.pool).await?;
    let result = on_input_receipt_in_tx(
        &mut tx,
        first.command_id,
        "go_input",
        &InputReceipt::TransmissionStarted,
        InputState::Transmitting,
        Uuid::now_v7(),
    )
    .await;
    assert!(result.is_err());
    tx.rollback().await?;
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("cancelled".into(), None))
    );
    Ok(())
}

async fn start_pending(
    env: &Env,
    choice: &AuthorizedGoChoice,
) -> Result<StartedNamedExecution, NamedError> {
    let mut tx = crate::db::begin(&env.pool).await.map_err(NamedError::Db)?;
    let started = match start_execution_in_tx(
        &mut tx,
        choice.owner_id,
        env.seed.conversation_id,
        choice,
        Uuid::now_v7(),
        at(10),
        &validation_context(),
    )
    .await
    {
        Ok(started) => started,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(error);
        }
    };
    tx.commit().await.map_err(NamedError::Db)?;
    Ok(started)
}

async fn claim_named(
    env: &Env,
    row: &CommandRow,
    context: NamedValidationContext,
) -> Result<bool, sqlx::Error> {
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    outbox::claim_for_send_for_named_context(&env.pool, row, &capabilities, context)
        .await
        .map(|claim| claim.is_some())
}

async fn assert_claim_waits_pair_before_queue(env: &Env, row: CommandRow) -> TestResult {
    let mut holder = crate::db::begin(&env.pool).await?;
    go_usage::lock_poll_pair_in_tx(&mut holder, env.seed.owner_id, ACCOUNT).await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pool = env.pool.clone();
    let task = tokio::spawn(async move {
        let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
        outbox::claim_for_send_for_named_context(&pool, &row, &capabilities, validation_context())
            .await
            .map(|claim| claim.is_some())
    });
    let blocked = tokio::time::timeout(
        Duration::from_secs(2),
        wait_backends_blocked(&env.pool, holder_pid),
    )
    .await;
    if !matches!(blocked, Ok(Ok(()))) {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("outbox claim did not wait for the held pair".into());
    }
    if queue_locked_nowait(&env.pool, env.seed.conversation_id).await? {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("outbox claim held the queue while waiting for the pair".into());
    }
    holder.commit().await?;
    assert!(
        task.await.map_err(|error| error.to_string())??,
        "claim must succeed after the pair is released"
    );
    Ok(())
}

#[tokio::test]
async fn outbox_go_input_claim_locks_pair_before_queue() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "claim-pair-input", "hello").await?;
    dispatch_named(&env).await?;
    let row = command_row(&env.pool, first.command_id).await?;
    assert_claim_waits_pair_before_queue(&env, row).await
}

#[tokio::test]
async fn outbox_go_start_claim_locks_pair_before_queue() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start_pending(&env, &env.choice).await?;
    let row = command_row(&env.pool, started.command_id).await?;
    assert_claim_waits_pair_before_queue(&env, row).await
}

#[tokio::test]
async fn outbox_go_steer_claim_locks_pair_before_queue() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "steer-pair-running", "hello").await?;
    dispatch_named(&env).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, first.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    let second = submit(&env, &env.choice, "steer-pair-queued", "merge").await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let steer_id = steer_input_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        second.input_id,
        &env.choice,
        Uuid::now_v7(),
        at(10),
        &validation_context(),
    )
    .await?;
    tx.commit().await?;
    let row = command_row(&env.pool, steer_id).await?;
    assert_claim_waits_pair_before_queue(&env, row).await
}

#[tokio::test]
async fn outbox_claim_queue_control_waits_on_held_queue() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "claim-queue-control", "hello").await?;
    dispatch_named(&env).await?;
    let row = command_row(&env.pool, first.command_id).await?;

    let mut holder = crate::db::begin(&env.pool).await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(env.seed.conversation_id)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pool = env.pool.clone();
    let task = tokio::spawn(async move {
        let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
        outbox::claim_for_send_for_named_context(&pool, &row, &capabilities, validation_context())
            .await
            .map(|claim| claim.is_some())
    });
    let blocked = tokio::time::timeout(
        Duration::from_secs(2),
        wait_backends_blocked(&env.pool, holder_pid),
    )
    .await;
    if !matches!(blocked, Ok(Ok(()))) {
        let _ = holder.rollback().await;
        let _ = task.await;
        return Err("claim control did not wait for the held queue".into());
    }
    holder.commit().await?;
    assert!(
        task.await.map_err(|error| error.to_string())??,
        "claim must succeed after the queue is released"
    );
    Ok(())
}

#[tokio::test]
async fn go_input_claim_requires_assigned_turn_and_owned_dispatch_slot() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "claim-safety", "hello").await?;
    dispatch_named(&env).await?;
    let row = command_row(&env.pool, first.command_id).await?;

    assert!(
        claim_named(&env, &row, validation_context()).await?,
        "positive control: assigned turn and owned slot can claim"
    );
    release_claim(&env.pool, first.command_id).await?;

    sqlx::query("delete from quota_turn_assignments where turn_id=$1")
        .bind(first.command_id)
        .execute(&env.pool)
        .await?;
    assert!(
        !claim_named(&env, &row, validation_context()).await?,
        "missing turn assignment must block send"
    );
    sqlx::query(
        "insert into quota_turn_assignments
           (turn_id,owner_id,conversation_id,harness,subscription,account,billing,
            state,cancelled_at,updated_at)
         values($1,$2,$3,'opencode','opencode',$4,'paid','cancelled',now(),now())",
    )
    .bind(first.command_id)
    .bind(env.seed.owner_id)
    .bind(env.seed.conversation_id)
    .bind(ACCOUNT)
    .execute(&env.pool)
    .await?;
    assert!(
        !claim_named(&env, &row, validation_context()).await?,
        "cancelled turn assignment must block send"
    );
    sqlx::query(
        "update quota_turn_assignments
            set state='uncertain', cancelled_at=null,
                transmission_started_at=now(), updated_at=now()
          where turn_id=$1",
    )
    .bind(first.command_id)
    .execute(&env.pool)
    .await?;
    assert!(
        !claim_named(&env, &row, validation_context()).await?,
        "uncertain turn assignment must block send"
    );
    sqlx::query(
        "update quota_turn_assignments
            set state='assigned', transmission_started_at=null, updated_at=now()
          where turn_id=$1",
    )
    .bind(first.command_id)
    .execute(&env.pool)
    .await?;
    sqlx::query(
        "update queue_state
            set run_slot='free', run_slot_input_id=null, run_slot_attempt=null
          where conversation_id=$1",
    )
    .bind(env.seed.conversation_id)
    .execute(&env.pool)
    .await?;
    assert!(
        !claim_named(&env, &row, validation_context()).await?,
        "lost dispatch slot must block send"
    );
    sqlx::query(
        "update queue_state
            set run_slot='dispatching', run_slot_input_id=$2, run_slot_attempt=2
          where conversation_id=$1",
    )
    .bind(env.seed.conversation_id)
    .bind(first.input_id)
    .execute(&env.pool)
    .await?;
    assert!(
        !claim_named(&env, &row, validation_context()).await?,
        "slot owned by another attempt must block send"
    );
    sqlx::query("update queue_state set run_slot_attempt=1 where conversation_id=$1")
        .bind(env.seed.conversation_id)
        .execute(&env.pool)
        .await?;
    assert!(
        claim_named(&env, &row, validation_context()).await?,
        "restored assignment and owned slot may claim"
    );
    Ok(())
}

#[tokio::test]
async fn named_dispatch_control_requires_trusted_context_without_fallback() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _a = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "dispatch-control", "hello").await?;
    assert!(matches!(
        crate::delivery::dispatch::dispatch_next_with_named_context(
            &env.pool,
            env.seed.conversation_id,
            gate(),
            None,
            Uuid::now_v7(),
        )
        .await?,
        DispatchOutcome::Blocked(reasons)
            if reasons.contains(&BlockReason::NamedBinding("source_unavailable"))
    ));
    let unchanged: (String, i32) =
        sqlx::query_as("select delivery_state, dispatch_attempt from commands where id=$1")
            .bind(first.command_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(unchanged, ("held".into(), 0));
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. }
            if command_id == first.command_id
    ));
    Ok(())
}

async fn named_command_state(
    pool: &PgPool,
    command: Uuid,
) -> Result<(String, Option<String>, Option<serde_json::Value>), sqlx::Error> {
    sqlx::query_as("select delivery_state, last_status, result from commands where id=$1")
        .bind(command)
        .fetch_one(pool)
        .await
}

async fn input_state(pool: &PgPool, input: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input)
        .fetch_one(pool)
        .await
}

fn named_outcome(
    command: Uuid,
    attempt: u32,
    kind: canterlot_proto::worker::v1::NamedGoCommandOutcomeKind,
) -> canterlot_proto::worker::v1::NamedGoCommandOutcome {
    canterlot_proto::worker::v1::NamedGoCommandOutcome {
        command_id: command.to_string(),
        dispatch_attempt: attempt,
        restore_generation: RESTORE.to_string(),
        connection_id: CONNECTION.to_string(),
        kind: kind as i32,
        reason: String::new(),
    }
}

#[tokio::test]
async fn collision_outcome_preserves_claim_uncertainty_and_late_acceptance() -> TestResult {
    use canterlot_proto::worker::v1::NamedGoCommandOutcomeKind;
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "collision-late", CANARY).await?;
    dispatch_named(&env).await?;
    let row = command_row(&env.pool, first.command_id).await?;
    assert!(claim_named(&env, &row, validation_context()).await?);
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("assigned".into(), None))
    );

    let outcome = named_outcome(first.command_id, 1, NamedGoCommandOutcomeKind::Collision);
    assert_eq!(
        apply_named_command_outcome(
            &env.pool,
            env.seed.machine_id,
            CONNECTION,
            RESTORE,
            &outcome,
            || true,
        )
        .await?,
        NamedOutcomeApply::Conflict
    );
    assert_eq!(
        named_command_state(&env.pool, first.command_id).await?,
        (
            "completed".into(),
            Some("collision".into()),
            Some(serde_json::json!({"status": "collision"}))
        )
    );
    assert_eq!(
        input_state(&env.pool, first.input_id).await?,
        "acceptance_unconfirmed"
    );
    let queue: (String, Option<Uuid>, serde_json::Value) = sqlx::query_as(
        "select run_slot, run_slot_input_id, pause_reasons from queue_state where conversation_id=$1",
    )
    .bind(env.seed.conversation_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(queue.0, "free");
    assert!(queue.1.is_none());
    assert!(queue.2.to_string().contains("unconfirmed_delivery"));
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("uncertain".into(), None))
    );

    // Повтор, чужая попытка и неверное соединение ничего не меняют.
    let before = named_command_state(&env.pool, first.command_id).await?;
    for bad in [
        outcome.clone(),
        named_outcome(first.command_id, 2, NamedGoCommandOutcomeKind::Collision),
        canterlot_proto::worker::v1::NamedGoCommandOutcome {
            connection_id: Uuid::now_v7().to_string(),
            ..outcome.clone()
        },
    ] {
        assert_eq!(
            apply_named_command_outcome(
                &env.pool,
                env.seed.machine_id,
                CONNECTION,
                RESTORE,
                &bad,
                || true,
            )
            .await?,
            NamedOutcomeApply::Ignored
        );
    }
    assert_eq!(
        named_command_state(&env.pool, first.command_id).await?,
        before
    );

    // Поздняя достоверная квитанция исходного хода снимает неопределённость и
    // возвращает слот, не подменяя исход конфликтом.
    apply_input_receipt(
        &env.pool,
        first.command_id,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(input_state(&env.pool, first.input_id).await?, "accepted");
    let queue: (String, Option<Uuid>, serde_json::Value) = sqlx::query_as(
        "select run_slot, run_slot_input_id, pause_reasons from queue_state where conversation_id=$1",
    )
    .bind(env.seed.conversation_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(queue.0, "running");
    assert_eq!(queue.1, Some(first.input_id));
    assert!(!queue.2.to_string().contains("unconfirmed_delivery"));
    assert_eq!(
        named_command_state(&env.pool, first.command_id).await?,
        ("completed".into(), Some("accepted".into()), None)
    );
    apply_run_finished(
        &env.pool,
        started.execution_id,
        first.command_id,
        Uuid::now_v7(),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn collision_outcome_on_steer_keeps_running_slot_and_marks_target_uncertain() -> TestResult {
    use canterlot_proto::worker::v1::NamedGoCommandOutcomeKind;
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let running = submit(&env, &env.choice, "steer-running", "first").await?;
    dispatch_named(&env).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&env.pool, running.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    let queued = submit(&env, &env.choice, "steer-target", "second").await?;
    let steer_id = {
        let mut tx = crate::db::begin(&env.pool).await?;
        let id = steer_input_in_tx(
            &mut tx,
            env.seed.owner_id,
            env.seed.conversation_id,
            queued.input_id,
            &env.choice,
            Uuid::now_v7(),
            at(10),
            &validation_context(),
        )
        .await?;
        tx.commit().await?;
        id
    };
    let row = command_row(&env.pool, steer_id).await?;
    assert!(claim_named(&env, &row, validation_context()).await?);
    let outcome = named_outcome(steer_id, 1, NamedGoCommandOutcomeKind::Collision);
    assert_eq!(
        apply_named_command_outcome(
            &env.pool,
            env.seed.machine_id,
            CONNECTION,
            RESTORE,
            &outcome,
            || true,
        )
        .await?,
        NamedOutcomeApply::Conflict
    );
    assert_eq!(
        input_state(&env.pool, queued.input_id).await?,
        "acceptance_unconfirmed"
    );
    let queue: (String, Option<Uuid>, serde_json::Value) = sqlx::query_as(
        "select run_slot, run_slot_input_id, pause_reasons from queue_state where conversation_id=$1",
    )
    .bind(env.seed.conversation_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(queue.0, "running");
    assert_eq!(queue.1, Some(running.input_id));
    assert!(queue.2.to_string().contains("unconfirmed_delivery"));
    assert_eq!(
        named_command_state(&env.pool, steer_id).await?,
        (
            "completed".into(),
            Some("collision".into()),
            Some(serde_json::json!({"status": "collision"}))
        )
    );
    // Позднее доказательство вливания снимает паузу, не занимая второй слот.
    apply_input_receipt(
        &env.pool,
        steer_id,
        1,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(input_state(&env.pool, queued.input_id).await?, "accepted");
    let queue: (String, Option<Uuid>, serde_json::Value) = sqlx::query_as(
        "select run_slot, run_slot_input_id, pause_reasons from queue_state where conversation_id=$1",
    )
    .bind(env.seed.conversation_id)
    .fetch_one(&env.pool)
    .await?;
    assert_eq!(queue.0, "running");
    assert_eq!(queue.1, Some(running.input_id));
    assert!(!queue.2.to_string().contains("unconfirmed_delivery"));
    let _ = started;
    Ok(())
}

#[tokio::test]
async fn collision_outcome_on_start_leaves_explicit_owner_lost_uncertainty() -> TestResult {
    use canterlot_proto::worker::v1::NamedGoCommandOutcomeKind;
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start_pending(&env, &env.choice).await?;
    let outcome = named_outcome(started.command_id, 1, NamedGoCommandOutcomeKind::Collision);
    assert_eq!(
        apply_named_command_outcome(
            &env.pool,
            env.seed.machine_id,
            CONNECTION,
            RESTORE,
            &outcome,
            || true,
        )
        .await?,
        NamedOutcomeApply::Conflict
    );
    let state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(started.execution_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(state, "owner_lost");
    let pause: serde_json::Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(env.seed.conversation_id)
            .fetch_one(&env.pool)
            .await?;
    assert!(pause.to_string().contains("owner_lost"));
    assert_eq!(
        named_command_state(&env.pool, started.command_id).await?,
        (
            "completed".into(),
            Some("collision".into()),
            Some(serde_json::json!({"status": "collision"}))
        )
    );
    // Попытка объявить прежний старт живым не обходит неопределённость.
    assert!(
        crate::executions::set_state(
            &env.pool,
            started.execution_id,
            ExecutionState::Running,
            None,
            Uuid::now_v7(),
        )
        .await
        .is_err()
    );
    assert_eq!(
        apply_named_command_outcome(
            &env.pool,
            env.seed.machine_id,
            CONNECTION,
            RESTORE,
            &outcome,
            || true,
        )
        .await?,
        NamedOutcomeApply::Ignored
    );
    Ok(())
}

#[tokio::test]
async fn collision_outcome_is_ignored_when_connection_changes_during_db_wait() -> TestResult {
    use canterlot_proto::worker::v1::NamedGoCommandOutcomeKind;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let _started = start(&env, &env.choice).await?;
    let first = submit(&env, &env.choice, "collision-stale-conn", CANARY).await?;
    dispatch_named(&env).await?;
    let outcome = named_outcome(first.command_id, 1, NamedGoCommandOutcomeKind::Collision);
    let mut holder = crate::db::begin(&env.pool).await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(env.seed.conversation_id)
        .execute(&mut *holder)
        .await?;
    let replaced = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&replaced);
    let pool = env.pool.clone();
    let machine = env.seed.machine_id;
    let apply = tokio::spawn(async move {
        apply_named_command_outcome(&pool, machine, CONNECTION, RESTORE, &outcome, || {
            !flag.load(Ordering::SeqCst)
        })
        .await
    });
    // Ждём, пока транзакция исхода действительно встанет на замок очереди.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname = current_database()
                    and wait_event_type = 'Lock'
                    and query ilike '%queue_state%'",
            )
            .fetch_one(&env.pool)
            .await?;
            if blocked > 0 {
                break Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    replaced.store(true, Ordering::SeqCst);
    holder.commit().await?;
    assert_eq!(apply.await??, NamedOutcomeApply::Ignored);
    assert_eq!(
        named_command_state(&env.pool, first.command_id).await?,
        ("pending".into(), None, None)
    );
    assert_eq!(input_state(&env.pool, first.input_id).await?, "dispatched");
    assert_eq!(
        assignment_state(&env.pool, first.command_id).await?,
        Some(("assigned".into(), None))
    );
    Ok(())
}

async fn purge_test_workload(env: &Env) -> Result<quota_turns::TurnWorkload, sqlx::Error> {
    let mut conn = env.pool.acquire().await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, ACCOUNT).expect("test pair");
    quota_turns::turn_workload_in_tx(&mut conn, env.seed.owner_id, &pair).await
}

async fn claim_purge_test_input(env: &Env, command: Uuid) -> TestResult {
    assert!(matches!(
        dispatch_named(env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. } if command_id == command
    ));
    let row = command_row(&env.pool, command).await?;
    assert!(claim_named(env, &row, validation_context()).await?);
    Ok(())
}

async fn purge_test_journal(
    env: &Env,
    journal: Uuid,
    seq: u64,
    body: canterlot_proto::worker::v1::record_body::Body,
) -> TestResult {
    use crate::ingest::{Ingest, IngestOutcome, JournalKind};
    use canterlot_proto::worker::v1::{JournalRecord, JournalRecords, RecordBody};

    let outcome = Ingest::new(env.pool.clone())
        .apply_batch(
            env.seed.machine_id,
            &env.seed.credential_digest(),
            JournalKind::Sj,
            &JournalRecords {
                journal_id: journal.to_string(),
                records: vec![JournalRecord {
                    seq,
                    body: Some(RecordBody { body: Some(body) }),
                }],
            },
        )
        .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: seq });
    Ok(())
}

async fn purge_test_conversation(env: &Env, execution: Uuid, command: Uuid) -> TestResult {
    let pool = &env.pool;
    let owner = env.seed.owner_id;
    let conversation = env.seed.conversation_id;
    let directory = testkit::scratch_dir()?;
    let (_config, store) = testkit::test_blob_store(directory.path());
    for _ in 0..2 {
        crate::deletion::purge(
            pool,
            store.as_ref(),
            owner,
            conversation,
            DateTime::<Utc>::MAX_UTC,
            "named-permanent-purge",
            Uuid::now_v7(),
        )
        .await?;
    }
    quota_turns::tests::assert_purged_clean(pool, conversation, execution, command, CANARY).await?;
    Ok(())
}

#[tokio::test]
async fn named_purge_retains_uncovered_paid_input() -> TestResult {
    use canterlot_proto::worker::v1::{JournalOpened, RunEnd, RunFinished, record_body::Body};

    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    let pool = &env.pool;
    let owner = env.seed.owner_id;
    let conversation = env.seed.conversation_id;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let execution = started.execution_id;
    let journal = Uuid::now_v7();
    purge_test_journal(
        &env,
        journal,
        1,
        Body::JournalOpened(JournalOpened {
            execution_id: execution.to_string(),
            generation: started.generation.try_into()?,
            supervisor_protocol_version: 1,
        }),
    )
    .await?;
    let finished = |command: Uuid| {
        Body::RunFinished(RunFinished {
            execution_id: execution.to_string(),
            input_command_id: command.to_string(),
            duration_ms: 1000,
            end: RunEnd::Completed as i32,
            ..Default::default()
        })
    };

    // Пины назначения должны относиться к активации, отмеченной часами БД.
    let mut tx = crate::db::begin(pool).await?;
    let now = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let completed = submit_input_in_tx(
        &mut tx,
        &SubmitInput {
            owner_id: owner,
            conversation_id: conversation,
            idempotency_key: "completed-control".into(),
            content: text("completed"),
            received_at: now,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
        &env.choice,
        now,
        &validation_context(),
    )
    .await?;
    tx.commit().await?;
    claim_purge_test_input(&env, completed.command_id).await?;
    for receipt in [InputReceipt::TransmissionStarted, InputReceipt::Accepted] {
        apply_input_receipt(pool, completed.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    purge_test_journal(&env, journal, 2, finished(completed.command_id)).await?;
    assert_eq!(
        assignment_state(pool, completed.command_id).await?,
        Some(("completed".into(), Some(1)))
    );

    let cancelled = submit(&env, &env.choice, "cancelled-control", "cancelled").await?;
    claim_purge_test_input(&env, cancelled.command_id).await?;
    apply_input_receipt(
        pool,
        cancelled.command_id,
        1,
        InputReceipt::RejectedBeforeTransmission {
            reason: "resource_limit".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        assignment_state(pool, cancelled.command_id).await?,
        Some(("cancelled".into(), None))
    );

    let unresolved = submit(&env, &env.choice, "unresolved", CANARY).await?;
    let command = unresolved.command_id;
    claim_purge_test_input(&env, command).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(pool, command, 1, receipt, Uuid::now_v7()).await?;
    }
    let mut conn = pool.acquire().await?;
    assert!(matches!(
        quota_turns::authoritative_turn_in_tx(&mut conn, owner, env.seed.machine_id, command).await?,
        quota_turns::TurnAuthorityLookup::Valid(turn)
            if turn.execution_id == execution && turn.binding.billing == quota_turns::TurnBilling::Paid
    ));
    drop(conn);
    let before = purge_test_workload(&env).await?;
    assert_eq!(
        (
            before.active_paid,
            before.uncertain_paid,
            before.awaiting_reflection_paid
        ),
        (1, 1, 1)
    );
    stop_execution(&env, execution).await?;
    assert_eq!(
        assignment_state(pool, command).await?,
        Some(("uncertain".into(), None))
    );
    assert_eq!(purge_test_workload(&env).await?, before);

    crate::deletion::trash(pool, owner, conversation, "named-trash", Uuid::now_v7()).await?;
    assert_eq!(purge_test_workload(&env).await?, before);
    crate::deletion::restore(pool, owner, conversation, "named-restore", Uuid::now_v7()).await?;
    assert_eq!(purge_test_workload(&env).await?, before);
    crate::deletion::trash(pool, owner, conversation, "named-retrash", Uuid::now_v7()).await?;

    let connection = AuthenticatedConnection {
        machine_id: env.seed.machine_id,
        connection_id: CONNECTION,
    };
    let poll = start_snapshot(pool, owner, connection, 310).await?;
    assert_eq!(poll.completion_boundary, 1);

    purge_test_conversation(&env, execution, command).await?;
    let after_purge = purge_test_workload(&env).await?;
    publish_started_snapshot(pool, owner, connection, &poll, 310).await?;
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut *pool.acquire().await?,
            owner,
            ACCOUNT,
            poll.request.attempt,
        )
        .await?
    );
    let after_poll = purge_test_workload(&env).await?;

    purge_test_journal(&env, journal, 3, finished(command)).await?;
    let cursor: (i64, bool, bool) = sqlx::query_as(
        "select committed_seq, closed, discarded from journal_cursors where journal_id=$1",
    )
    .bind(journal)
    .fetch_one(pool)
    .await?;
    assert_eq!(cursor, (3, true, true));
    quota_turns::tests::assert_purged_clean(pool, conversation, execution, command, CANARY).await?;
    let counters: (i64, i64) = sqlx::query_as(
        "select completion_seq, covered_completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(ACCOUNT)
    .fetch_one(pool)
    .await?;
    assert_eq!(counters, (1, 1));
    assert_eq!(
        (after_purge.unobserved_paid(), after_poll.unobserved_paid()),
        (2, 1),
        "purge and a poll covering only the completed turn must retain possible paid work exactly once; after purge: {after_purge:?}, after poll: {after_poll:?}"
    );
    assert_eq!(purge_test_workload(&env).await?, after_poll);
    let next_poll = start_snapshot(pool, owner, connection, 620).await?;
    assert_eq!(next_poll.completion_boundary, 1);
    publish_started_snapshot(pool, owner, connection, &next_poll, 620).await?;
    assert_eq!(purge_test_workload(&env).await?, after_poll);
    Ok(())
}

#[tokio::test]
async fn named_purge_free_input_creates_no_paid_workload() -> TestResult {
    let env = setup(MODEL_FREE, GoPricing::Free).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "free-control", CANARY).await?;
    claim_purge_test_input(&env, input.command_id).await?;
    for receipt in [
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(&env.pool, input.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    let before = purge_test_workload(&env).await?;
    assert_eq!((before.free, before.unobserved_paid()), (1, 0));
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "named-free-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, started.execution_id, input.command_id).await?;
    assert_eq!(purge_test_workload(&env).await?.unobserved_paid(), 0);
    Ok(())
}

#[tokio::test]
async fn named_purge_keeps_claimed_input_without_transmission_receipt() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "claimed", CANARY).await?;
    claim_purge_test_input(&env, input.command_id).await?;
    let assignment = quota_turns::turn_assignment_in_tx(
        &mut *env.pool.acquire().await?,
        env.seed.owner_id,
        input.command_id,
    )
    .await?
    .expect("claimed assignment");
    assert_eq!(assignment.state, quota_turns::TurnState::Assigned);
    assert!(assignment.transmission_started_at.is_none());
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "claimed-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, started.execution_id, input.command_id).await?;
    let workload = purge_test_workload(&env).await?;
    assert_eq!((workload.active_paid, workload.uncertain_paid), (1, 1));
    Ok(())
}

#[tokio::test]
async fn named_purge_excludes_unclaimed_first_attempt() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "unclaimed", CANARY).await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 1, .. } if command_id == input.command_id
    ));
    assert_eq!(purge_test_workload(&env).await?.active_paid, 1);
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "unclaimed-trash",
        Uuid::now_v7(),
    )
    .await?;
    let row = command_row(&env.pool, input.command_id).await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    crate::deletion::delete_side_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        Uuid::now_v7(),
    )
    .await?;
    let pool = env.pool.clone();
    let claim = tokio::spawn(async move {
        let capabilities = vec!["pilot_v1".into(), "go_execution_v1".into()];
        outbox::claim_for_send_for_named_context(&pool, &row, &capabilities, validation_context())
            .await
    });
    let blocked = wait_backends_blocked(&env.pool, pid).await;
    tx.commit().await?;
    assert!(claim.await??.is_none());
    blocked?;
    quota_turns::tests::assert_purged_clean(
        &env.pool,
        env.seed.conversation_id,
        started.execution_id,
        input.command_id,
        CANARY,
    )
    .await?;
    assert_eq!(purge_test_workload(&env).await?.unobserved_paid(), 0);
    Ok(())
}

#[tokio::test]
async fn named_purge_failed_side_input_survives_rollback_and_source_changes() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    let pool = &env.pool;
    let owner = env.seed.owner_id;
    let conversation = env.seed.conversation_id;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let execution = started.execution_id;
    let input = submit(&env, &env.choice, "active-side", CANARY).await?;
    let command = input.command_id;
    claim_purge_test_input(&env, command).await?;
    for receipt in [InputReceipt::TransmissionStarted, InputReceipt::Accepted] {
        apply_input_receipt(pool, command, 1, receipt, Uuid::now_v7()).await?;
    }
    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Failed, Some("crashed")),
    ] {
        crate::executions::set_state(pool, execution, state, outcome, Uuid::now_v7()).await?;
    }
    assert_eq!(
        assignment_state(pool, command).await?,
        Some(("active".into(), None))
    );

    // Связь боковой копии нужна для проверки уборки, а не для запуска форка.
    let parent = testkit::seed_conversation(pool, owner, env.seed.machine_id).await;
    sqlx::query("update conversations set side_of=$2 where id=$1")
        .bind(conversation)
        .bind(parent)
        .execute(pool)
        .await?;
    let mut tx = crate::db::begin(pool).await?;
    crate::deletion::delete_side_in_tx(&mut tx, owner, conversation, Uuid::now_v7()).await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, ACCOUNT)?;
    let inside = quota_turns::turn_workload_in_tx(&mut tx, owner, &pair).await?;
    tx.rollback().await?;
    assert_eq!((inside.active_paid, inside.uncertain_paid), (1, 1));
    let after_rollback = purge_test_workload(&env).await?;
    assert_eq!(
        (after_rollback.active_paid, after_rollback.uncertain_paid),
        (1, 0)
    );
    assert_eq!(
        assignment_state(pool, command).await?,
        Some(("active".into(), None))
    );

    crate::deletion::trash(pool, owner, parent, "parent-trash", Uuid::now_v7()).await?;
    quota_turns::tests::assert_purged_clean_with_rollup(
        pool,
        conversation,
        execution,
        command,
        CANARY,
        Some(parent),
    )
    .await?;
    let after_purge = purge_test_workload(&env).await?;
    assert_eq!(
        (after_purge.active_paid, after_purge.uncertain_paid),
        (1, 1)
    );

    declarations(
        pool,
        owner,
        env.seed.machine_id,
        PROFILE,
        REV_B,
        &[MODEL_PAID],
    )
    .await?;
    let mut tx = crate::db::begin(pool).await?;
    go_usage::reconcile_declared_sources_in_tx(
        &mut tx,
        owner,
        env.seed.machine_id,
        &[ACCOUNT.into()],
        at(350),
    )
    .await?;
    let rotated = go_usage::load_poll_state_in_tx(&mut tx, owner, ACCOUNT)
        .await?
        .and_then(|state| state.source)
        .expect("rotated source");
    assert_eq!(
        (rotated.profile_id, rotated.binding_revision),
        (PROFILE, REV_B)
    );
    assert_eq!(
        quota_turns::turn_workload_in_tx(&mut tx, owner, &pair)
            .await?
            .unobserved_paid(),
        1
    );
    let no_sources = GoDeclarations {
        schema_version: SCHEMA_VERSION,
        ..Default::default()
    };
    go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        env.seed.machine_id,
        CONNECTION,
        RESTORE,
        true,
        Some(&no_sources),
        at(360),
    )
    .await?;
    go_usage::reconcile_declared_sources_in_tx(
        &mut tx,
        owner,
        env.seed.machine_id,
        &[ACCOUNT.into()],
        at(360),
    )
    .await?;
    assert!(
        go_usage::load_poll_state_in_tx(&mut tx, owner, ACCOUNT)
            .await?
            .expect("poll state")
            .source
            .is_none()
    );
    assert_eq!(
        quota_turns::turn_workload_in_tx(&mut tx, owner, &pair)
            .await?
            .unobserved_paid(),
        1
    );
    tx.commit().await?;

    // Дальше стенд подставляет сопоставления профилей и меток; управляемый
    // реестр не умеет переименовывать профиль.
    let replacement_profile = Uuid::now_v7();
    let mut tx = crate::db::begin(pool).await?;
    for (account, profile_id, binding_revision) in [
        ("renamed-source", PROFILE, REV_B),
        (ACCOUNT, replacement_profile, REV_A),
    ] {
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            account,
            PollSource {
                machine_id: env.seed.machine_id,
                profile_id,
                binding_revision,
            },
            at(400),
        )
        .await?;
    }
    let renamed_pair = QuotaPair::new(GO_SUBSCRIPTION, "renamed-source")?;
    let renamed = quota_turns::turn_workload_in_tx(&mut tx, owner, &renamed_pair).await?;
    let unproven = quota_turns::turn_workload_in_tx(&mut tx, owner, &pair).await?;
    assert_eq!(renamed.unobserved_paid(), 1);
    assert_eq!(unproven.unobserved_paid(), 1);

    // Готовность двух профилей не устанавливает их связь с прежней подпиской.
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        env.seed.machine_id,
        CONNECTION,
        RESTORE,
        true,
        Some(&GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: [
                (ACCOUNT, replacement_profile, REV_A),
                ("renamed-source", PROFILE, REV_B),
            ]
            .into_iter()
            .map(|(account, profile, revision)| GoSourceDeclaration {
                account: account.into(),
                profile_id: profile.to_string(),
                binding_revision: revision.to_string(),
                source_state: GoSourceState::Ready as i32,
            })
            .collect(),
            launches: Vec::new(),
        }),
        at(400),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    let replacement = quota_turns::turn_workload_in_tx(&mut tx, owner, &pair).await?;
    assert_eq!(replacement.unobserved_paid(), 1);
    let independent_pair = QuotaPair::new(GO_SUBSCRIPTION, "independent-source")?;
    go_usage::set_poll_source_in_tx(
        &mut tx,
        owner,
        &independent_pair.account,
        PollSource {
            machine_id: env.seed.machine_id,
            profile_id: Uuid::now_v7(),
            binding_revision: Uuid::now_v7(),
        },
        at(405),
    )
    .await?;
    assert_eq!(
        quota_turns::turn_workload_in_tx(&mut tx, owner, &independent_pair)
            .await?
            .unobserved_paid(),
        0
    );

    tx.commit().await?;
    declarations(
        pool,
        owner,
        env.seed.machine_id,
        PROFILE,
        REV_B,
        &[MODEL_PAID],
    )
    .await?;
    let mut tx = crate::db::begin(pool).await?;
    go_usage::reconcile_declared_sources_in_tx(
        &mut tx,
        owner,
        env.seed.machine_id,
        &[ACCOUNT.into()],
        at(410),
    )
    .await?;
    let restored = quota_turns::turn_workload_in_tx(&mut tx, owner, &pair).await?;
    assert_eq!(restored.unobserved_paid(), 1);
    tx.commit().await?;

    let other = testkit::seed(pool).await;
    let mut tx = crate::db::begin(pool).await?;
    go_usage::set_poll_source_in_tx(
        &mut tx,
        other.owner_id,
        "renamed-source",
        PollSource {
            machine_id: other.machine_id,
            profile_id: PROFILE,
            binding_revision: REV_B,
        },
        at(400),
    )
    .await?;
    let other_workload =
        quota_turns::turn_workload_in_tx(&mut tx, other.owner_id, &renamed_pair).await?;
    tx.commit().await?;
    assert_eq!(other_workload.unobserved_paid(), 0);
    Ok(())
}

#[cfg(feature = "testkit")]
#[tokio::test]
async fn named_purge_keeps_reclaimed_attempt_despite_unsent_prefix() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "reclaimed", CANARY).await?;
    let command = input.command_id;
    claim_purge_test_input(&env, command).await?;
    let row = command_row(&env.pool, command).await?;
    outbox::test_release_claim(&env.pool, &row).await;
    let mut conn = env.pool.acquire().await?;
    assert_eq!(
        crate::quota_store::proven_unsent_through_in_tx(&mut conn, command).await?,
        Some(1)
    );
    drop(conn);
    assert!(claim_named(&env, &row, validation_context()).await?);
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "reclaimed-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, started.execution_id, command).await?;
    assert_eq!(purge_test_workload(&env).await?.unobserved_paid(), 1);
    Ok(())
}

#[tokio::test]
async fn named_purge_keeps_prior_attempt_without_continuous_unsent_proof() -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "previous-attempt", CANARY).await?;
    let command = input.command_id;
    claim_purge_test_input(&env, command).await?;
    apply_input_receipt(
        &env.pool,
        command,
        1,
        InputReceipt::DispatchDeferred {
            reason: "capability_missing".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        dispatch_named(&env).await?,
        DispatchOutcome::Dispatched { command_id, attempt: 2, .. } if command_id == command
    ));
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "previous-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, started.execution_id, command).await?;
    assert_eq!(purge_test_workload(&env).await?.unobserved_paid(), 1);
    Ok(())
}

async fn stopped_paid_input_for_purge()
-> Result<(Env, Uuid), Box<dyn std::error::Error + Send + Sync>> {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "settlement-race", CANARY).await?;
    let command = input.command_id;
    claim_purge_test_input(&env, command).await?;
    apply_input_receipt(
        &env.pool,
        command,
        1,
        InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await?;
    stop_execution(&env, started.execution_id).await?;
    Ok((env, command))
}

#[tokio::test]
async fn named_purge_waits_for_completion_before_archiving() -> TestResult {
    let (env, command) = stopped_paid_input_for_purge().await?;
    let owner = env.seed.owner_id;
    let conversation = env.seed.conversation_id;
    let mut completion = crate::db::begin(&env.pool).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *completion)
        .await?;
    let result = quota_turns::complete_turn_in_tx(&mut completion, owner, command, at(10)).await?;
    assert!(result.advanced_completion());
    let pool = env.pool.clone();
    let purge = tokio::spawn(async move {
        let mut tx = crate::db::begin(&pool).await?;
        crate::deletion::delete_side_in_tx(&mut tx, owner, conversation, Uuid::now_v7()).await?;
        tx.commit().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    });
    let blocked = wait_backends_blocked(&env.pool, pid).await;
    completion.commit().await?;
    purge.await??;
    blocked?;
    let after = purge_test_workload(&env).await?;
    assert_eq!(
        (
            after.active_paid,
            after.uncertain_paid,
            after.awaiting_reflection_paid
        ),
        (0, 0, 1)
    );
    Ok(())
}

#[tokio::test]
async fn named_purge_serializes_before_late_completion() -> TestResult {
    let (env, command) = stopped_paid_input_for_purge().await?;
    let owner = env.seed.owner_id;
    let mut purge = crate::db::begin(&env.pool).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *purge)
        .await?;
    crate::deletion::delete_side_in_tx(&mut purge, owner, env.seed.conversation_id, Uuid::now_v7())
        .await?;
    let pool = env.pool.clone();
    let completion = tokio::spawn(async move {
        let mut tx = crate::db::begin(&pool).await?;
        let result = quota_turns::complete_turn_in_tx(&mut tx, owner, command, at(10)).await?;
        tx.commit().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(result)
    });
    let blocked = wait_backends_blocked(&env.pool, pid).await;
    // До фиксации уборки видна ровно одна живая строка; после — только перенос.
    let before_commit = purge_test_workload(&env).await;
    purge.commit().await?;
    assert!(matches!(completion.await??, TurnCompletion::NoAssignment));
    blocked?;
    assert_eq!(before_commit?.unobserved_paid(), 1);
    let after = purge_test_workload(&env).await?;
    assert_eq!(
        (
            after.active_paid,
            after.uncertain_paid,
            after.awaiting_reflection_paid
        ),
        (1, 1, 0)
    );
    Ok(())
}

async fn purge_first_paid_attempt_after_nontransmission(receipt: InputReceipt) -> TestResult {
    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "never-transmitted", CANARY).await?;
    let command = input.command_id;
    claim_purge_test_input(&env, command).await?;
    assert_eq!(
        apply_input_receipt(&env.pool, command, 1, InputReceipt::Stored, Uuid::now_v7()).await?,
        ApplyOutcome::Applied {
            input_state: InputState::OnMachine
        }
    );
    assert_eq!(
        apply_input_receipt(&env.pool, command, 1, receipt, Uuid::now_v7()).await?,
        ApplyOutcome::Applied {
            input_state: InputState::Queued
        }
    );
    assert_eq!(
        assignment_state(&env.pool, command).await?,
        Some(("assigned".into(), None))
    );
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "nontransmission-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, started.execution_id, command).await?;
    assert_eq!(purge_test_workload(&env).await?.unobserved_paid(), 0);
    Ok(())
}

#[tokio::test]
async fn named_purge_excludes_withdrawn_first_attempt() -> TestResult {
    purge_first_paid_attempt_after_nontransmission(InputReceipt::Withdrawn).await
}

#[tokio::test]
async fn named_purge_excludes_deferred_first_attempt() -> TestResult {
    purge_first_paid_attempt_after_nontransmission(InputReceipt::DispatchDeferred {
        reason: "execution_stopped".into(),
    })
    .await
}

#[tokio::test]
async fn named_purge_keeps_attempt_after_stale_deferral_and_already_transmitted() -> TestResult {
    use crate::delivery::receipts::Ignored;

    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let input = submit(&env, &env.choice, "stale-deferral", CANARY).await?;
    let command = input.command_id;
    claim_purge_test_input(&env, command).await?;
    assert_eq!(
        apply_input_receipt(
            &env.pool,
            command,
            2,
            InputReceipt::DispatchDeferred {
                reason: "execution_stopped".into()
            },
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Ignored(Ignored::StaleAttempt)
    );
    assert_eq!(
        apply_input_receipt(
            &env.pool,
            command,
            1,
            InputReceipt::DispatchDeferred {
                reason: "already_transmitted".into()
            },
            Uuid::now_v7(),
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::AcceptanceUnconfirmed
        }
    );
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "stale-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, started.execution_id, command).await?;
    assert_eq!(purge_test_workload(&env).await?.unobserved_paid(), 1);
    Ok(())
}

#[tokio::test]
async fn named_purge_keeps_withdrawn_attempt_with_conflicting_transmission_evidence() -> TestResult
{
    use canterlot_proto::worker::v1::{InputTransmissionStarted, JournalOpened, record_body::Body};

    let env = setup(MODEL_PAID, GoPricing::Paid).await?;
    bind(&env, &env.choice).await?;
    let started = start(&env, &env.choice).await?;
    let execution = started.execution_id;
    let input = submit(&env, &env.choice, "contradictory-withdrawal", CANARY).await?;
    let command = input.command_id;
    claim_purge_test_input(&env, command).await?;
    assert_eq!(
        apply_input_receipt(
            &env.pool,
            command,
            1,
            InputReceipt::Withdrawn,
            Uuid::now_v7()
        )
        .await?,
        ApplyOutcome::Applied {
            input_state: InputState::Queued
        }
    );
    let journal = Uuid::now_v7();
    purge_test_journal(
        &env,
        journal,
        1,
        Body::JournalOpened(JournalOpened {
            execution_id: execution.to_string(),
            generation: started.generation.try_into()?,
            supervisor_protocol_version: 1,
        }),
    )
    .await?;
    purge_test_journal(
        &env,
        journal,
        2,
        Body::TransmissionStarted(InputTransmissionStarted {
            command_id: command.to_string(),
            dispatch_attempt: 1,
            machine_time_ms: 1000,
        }),
    )
    .await?;
    assert_eq!(
        assignment_state(&env.pool, command).await?,
        Some(("assigned".into(), None))
    );
    let (state, transmitted): (String, Option<i64>) =
        sqlx::query_as("select state, transmitted_machine_ms from inputs where id=$1")
            .bind(input.input_id)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!((state.as_str(), transmitted), ("queued", Some(1000)));

    stop_execution(&env, execution).await?;
    crate::deletion::trash(
        &env.pool,
        env.seed.owner_id,
        env.seed.conversation_id,
        "conflicting-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, execution, command).await?;
    assert_eq!(purge_test_workload(&env).await?.unobserved_paid(), 1);
    Ok(())
}

mod historical_subscription;
mod named_replacement;
