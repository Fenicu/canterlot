//! Регрессии владельческого HTTP-пути именованных чатов: безопасное
//! восстановление остановленного чата на новой ревизии того же профиля и
//! согласованность модели при ожидающей смене настроек в очереди и выдаче.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    config::{HubTimers, PriceConfig},
    delivery::{
        dispatch::{BlockReason, DispatchOutcome, GateInputs},
        receipts::{InputReceipt, apply_input_receipt, apply_run_finished},
    },
    go_declarations::{self, DeclarationOutcome},
    go_named::NamedAuthority,
    go_policy::PolicyNamedAuthority,
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
        RecordedPollReply,
    },
    http::{self, AppState},
    ingest::{Ingest, IngestOutcome, JournalKind},
    outbox::{self, CommandRow},
    pricing::PriceBook,
    session::Registry,
    session_tools::routing::{self, Candidate, Policy, TaskType},
    testkit::{self, TestClient},
};
use canterlot_proto::{
    go_declarations::SCHEMA_VERSION,
    worker::v1::{
        GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel, GoSourceDeclaration,
        GoSourceState, GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow,
        GoUsageWindowStatus, JournalRecord, JournalRecords, RecordBody, record_body,
    },
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::PgPool;
use tempfile::TempDir;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const ACCOUNT: &str = "go-primary";
const MODEL_PAID: &str = "opencode-go/test-paid";
const MODEL_ALT: &str = "opencode-go/test-alt";
const PROFILE_A: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0101);
const PROFILE_B: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0102);
const REV_A: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0111);
const REV_B: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0112);

fn at(seconds: i64) -> DateTime<Utc> {
    Utc::now() - ChronoDuration::seconds(60) + ChronoDuration::seconds(seconds)
}

fn price_book() -> PriceBook {
    let mut overrides = BTreeMap::new();
    for (model, input) in [(MODEL_PAID, 1.0), (MODEL_ALT, 1.5)] {
        overrides.insert(
            model.to_owned(),
            PriceConfig {
                input,
                output: input * 2.0,
                cache_read: Some(0.1),
                cache_write: None,
            },
        );
    }
    PriceBook::with_overrides(&overrides)
}

struct Fixture {
    pool: PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    credential: Vec<u8>,
    client: TestClient,
    _session: testkit::FakeSession,
    _dir: TempDir,
}

impl Fixture {
    fn named_context(&self) -> canterlot_hub::go_named::NamedValidationContext {
        canterlot_hub::go_named::NamedValidationContext::with_authority(
            self.connection,
            self.restore,
            Duration::from_secs(300),
            Arc::new(PolicyNamedAuthority::new(price_book())),
        )
    }

    async fn create(&self, key: &str, body: Value) -> testkit::TestResponse {
        self.client
            .send(Method::POST, "/api/v1/conversations", Some(key), Some(body))
            .await
    }
}

fn create_body(machine: Uuid) -> Value {
    json!({
        "machine_id": machine,
        "harness": "opencode",
        "workdir": "/tmp/w",
        "model": MODEL_PAID,
        "effort": "medium",
        "permission_mode": "bypass",
        "instruction_profile": "clean",
        "start": true,
        "go_intent": {"kind": "explicit", "account": ACCOUNT}
    })
}

async fn declare(f: &Fixture, profile: Uuid, revision: Uuid) -> TestResult {
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        f.owner,
        f.machine,
        f.connection,
        f.restore,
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
                models: vec![MODEL_PAID.into(), MODEL_ALT.into()],
                model_details: vec![
                    GoLaunchModel {
                        model: MODEL_PAID.into(),
                        efforts: vec!["medium".into(), "high".into()],
                        default_effort: "medium".into(),
                    },
                    GoLaunchModel {
                        model: MODEL_ALT.into(),
                        efforts: vec!["medium".into(), "high".into()],
                        default_effort: "medium".into(),
                    },
                ],
            }],
        }),
        at(0),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    Ok(())
}

async fn publish_snapshot_for(f: &Fixture, profile: Uuid, revision: Uuid) -> TestResult {
    let authenticated = AuthenticatedConnection {
        machine_id: f.machine,
        connection_id: f.connection,
    };
    {
        let mut tx = canterlot_hub::db::begin(&f.pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            f.owner,
            ACCOUNT,
            PollSource {
                machine_id: f.machine,
                profile_id: profile,
                binding_revision: revision,
            },
            at(0),
        )
        .await?;
        sqlx::query(
            "update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2",
        )
        .bind(f.owner)
        .bind(ACCOUNT)
        .execute(&mut *tx)
        .await?;
        go_usage::request_poll_in_tx(&mut tx, f.owner, ACCOUNT, at(0)).await?;
        tx.commit().await?;
    }
    let started = {
        let mut tx = canterlot_hub::db::begin(&f.pool).await?;
        let started = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: f.owner,
                account: ACCOUNT.to_owned(),
                connection: authenticated,
                restore_generation: f.restore,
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
        started
    };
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
            rolling: Some(window(20, fetched + ChronoDuration::minutes(2))),
            weekly: Some(window(20, fetched + ChronoDuration::minutes(2))),
            monthly: Some(window(20, fetched + ChronoDuration::minutes(2))),
        }),
        failure: None,
    };
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: f.owner,
            connection: authenticated,
            restore_generation: f.restore,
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

async fn fixture() -> Result<Fixture, Box<dyn std::error::Error + Send + Sync>> {
    let pool = testkit::db().await;
    let (mut deps, dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let restore = deps.installation.restore_generation;
    let authority: Arc<dyn NamedAuthority> = Arc::new(PolicyNamedAuthority::new(price_book()));
    let registry = Registry::new(HubTimers::default()).with_named_authority(authority);
    deps.registry = registry.clone();
    let state = AppState::new(deps).with_go_execution_for_tests();
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'go-owner-review')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await?;
    let credential = sha2::Sha256::digest(machine.as_bytes()).to_vec();
    sqlx::query("insert into machine_credentials(machine_id, token_sha256) values($1,$2)")
        .bind(machine)
        .bind(&credential)
        .execute(&pool)
        .await?;
    sqlx::query(
        "update machines set capabilities=array['pilot_v1','instructions_v1','session_tools_v1','go_execution_v1'],
                allowed_roots=$2::jsonb, availability='available', limits_ok=true
          where id=$1",
    )
    .bind(machine)
    .bind(json!(["/tmp"]).to_string())
    .execute(&pool)
    .await?;
    let capabilities = [
        "pilot_v1",
        "instructions_v1",
        "session_tools_v1",
        "go_declarations_v1",
        "go_execution_v1",
        "send_now_v1",
    ];
    let session = testkit::fake_session(&state.registry, machine, &capabilities, true);
    let connection = state
        .registry
        .connection_id(machine)
        .ok_or("missing connection")?;
    let modes = json!(["bypass", "owner", "ask", "read_only"]);
    sqlx::query(
        "insert into machine_harnesses
           (machine_id,harness,provider,title,settings_midsession,permission_modes,
            models,settings_midsession_effort,account,auth_required)
         values($1,'opencode','opencode','opencode',true,$2,'[]'::jsonb,true,'owner',$3)",
    )
    .bind(machine)
    .bind(&modes)
    .bind(json!([
        {"provider": "opencode-go", "reason": "logged_out"},
        {"provider": "opencode", "reason": "logged_out"}
    ]))
    .execute(&pool)
    .await?;
    let whitelist: Vec<Value> = [MODEL_PAID, MODEL_ALT]
        .iter()
        .map(|model| json!({"harness": "opencode", "model": model}))
        .collect();
    sqlx::query(
        "update owners set spawn_whitelist=$2::jsonb, spawn_whitelist_revision=1 where id=$1",
    )
    .bind(owner)
    .bind(Value::Array(whitelist).to_string())
    .execute(&pool)
    .await?;
    let policy = Policy {
        task_types: BTreeMap::from([(
            "routed".to_owned(),
            TaskType {
                title: "Routed Go".into(),
                candidates: vec![Candidate {
                    harness: "opencode".to_owned(),
                    model: MODEL_PAID.to_owned(),
                    effort: Some("medium".into()),
                    levels: None,
                    preset: None,
                    nudge: None,
                    exclude_workdirs: Vec::new(),
                    watchdog_minutes: None,
                    go_intent: None,
                }],
                preset: None,
                isolated: Some(false),
                expected_minutes: 60,
            },
        )]),
        providers: BTreeMap::new(),
        unlimited_models: Vec::new(),
        max_parallel: BTreeMap::new(),
        unknown_limits: routing::UnknownLimits::Allow,
    };
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    routing::save_policy(&mut tx, owner, Some(&policy), None).await?;
    tx.commit().await?;
    let mut fixture = Fixture {
        pool,
        owner,
        machine,
        connection,
        restore,
        credential,
        client: TestClient::in_process(http::router(state.clone())).as_owner(),
        _session: session,
        _dir: dir,
    };
    declare(&fixture, PROFILE_A, REV_A).await?;
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1,'opencode',$2,'named','fresh',$3,$4,$5,$3)",
    )
    .bind(owner)
    .bind(ACCOUNT)
    .bind(at(0))
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(&fixture.pool)
    .await?;
    publish_snapshot_for(&fixture, PROFILE_A, REV_A).await?;
    // Проверка фикстуры: соединение, записанное в источнике, совпадает с текущим.
    let connection_id: Uuid =
        sqlx::query_scalar("select connection_id from go_profile_sources where machine_id=$1")
            .bind(machine)
            .fetch_one(&fixture.pool)
            .await?;
    fixture.connection = connection_id;
    Ok(fixture)
}

fn execution_state_fact(
    execution_id: Uuid,
    generation: i64,
    state: &str,
    outcome: &str,
) -> record_body::Body {
    record_body::Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
        native_conversation_id: String::new(),
        execution_id: execution_id.to_string(),
        generation: generation as u64,
        state: state.into(),
        outcome: outcome.into(),
        fresh_fork: false,
        canonical_workdir: String::new(),
        canonical_source: String::new(),
        interrupted_git: None,
    })
}

async fn ingest_execution_states(
    f: &Fixture,
    execution_id: Uuid,
    states: &[(&str, &str)],
) -> TestResult {
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&f.pool)
        .await?;
    let bodies = states
        .iter()
        .map(|(state, outcome)| execution_state_fact(execution_id, generation, state, outcome))
        .collect::<Vec<_>>();
    let count = bodies.len() as u64;
    let records = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| JournalRecord {
                seq: index as u64 + 1,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    };
    let outcome = Ingest::new(f.pool.clone())
        .apply_batch(f.machine, &f.credential, JournalKind::Sj, &records)
        .await?;
    assert_eq!(
        outcome,
        IngestOutcome::Committed { up_to_seq: count },
        "worker journal was not committed"
    );
    Ok(())
}

async fn confirm_go_start(f: &Fixture, execution_id: Uuid) -> TestResult {
    ingest_execution_states(f, execution_id, &[("starting", ""), ("running", "")]).await
}

async fn stop_execution(f: &Fixture, execution_id: Uuid) -> TestResult {
    ingest_execution_states(
        f,
        execution_id,
        &[("stopping", ""), ("stopped", "user_stop")],
    )
    .await
}

async fn create_named(
    f: &Fixture,
    key: &str,
) -> Result<(Uuid, Uuid), Box<dyn std::error::Error + Send + Sync>> {
    let response = f.create(key, create_body(f.machine)).await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    let conversation: Uuid = serde_json::from_value(body["conversation_id"].clone())?;
    let execution_id: Uuid = serde_json::from_value(body["execution"]["execution_id"].clone())?;
    confirm_go_start(f, execution_id).await?;
    Ok((conversation, execution_id))
}

async fn post_input(
    f: &Fixture,
    conversation: Uuid,
    key: &str,
    text: &str,
) -> testkit::TestResponse {
    f.client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some(key),
            Some(json!({"content":[{"type":"text","text":text}]})),
        )
        .await
}

async fn patch_settings(
    f: &Fixture,
    conversation: Uuid,
    key: &str,
    body: Value,
) -> testkit::TestResponse {
    f.client
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{conversation}/settings"),
            Some(key),
            Some(body),
        )
        .await
}

async fn resume(f: &Fixture, conversation: Uuid, key: &str) -> testkit::TestResponse {
    f.client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/resume"),
            Some(key),
            Some(json!({"continue_queue": false})),
        )
        .await
}

fn gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec![
            "pilot_v1".into(),
            "instructions_v1".into(),
            "go_execution_v1".into(),
            "send_now_v1".into(),
        ],
    }
}

async fn dispatch(f: &Fixture, conversation: Uuid) -> Result<DispatchOutcome, sqlx::Error> {
    canterlot_hub::delivery::dispatch::dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate(),
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await
}

async fn command_row(pool: &PgPool, command_id: Uuid) -> Result<CommandRow, sqlx::Error> {
    sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
}

async fn claim_named(f: &Fixture, command_id: Uuid) -> Result<bool, sqlx::Error> {
    let row = command_row(&f.pool, command_id).await?;
    let capabilities = vec![
        "pilot_v1".to_owned(),
        "instructions_v1".to_owned(),
        "go_execution_v1".to_owned(),
        "send_now_v1".to_owned(),
    ];
    outbox::claim_for_send_for_named_context(&f.pool, &row, &capabilities, f.named_context())
        .await
        .map(|claim| claim.is_some())
}

async fn execution_count(f: &Fixture, conversation: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
}

async fn slot_name(f: &Fixture, conversation: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("select run_slot from queue_state where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
}

async fn active_workload(f: &Fixture, conversation: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from quota_turn_assignments
          where conversation_id=$1 and state in ('assigned','active','uncertain')",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
}

#[tokio::test]
async fn owner_resume_rotates_same_identity_and_preserves_strict_paths() -> TestResult {
    let f = fixture().await?;
    let (conversation, old_execution) = create_named(&f, "create-rotate").await?;
    let (old_binding, old_start_command, old_account_revision, old_catalog_generation): (
        Uuid,
        Uuid,
        i64,
        i64,
    ) = sqlx::query_as(
        "select b.binding_revision, c.id, b.account_revision, b.catalog_generation
           from go_execution_bindings b
           join commands c on c.id=$2 and c.execution_id=b.execution_id and c.kind='go_start'
          where b.execution_id=$1",
    )
    .bind(old_execution)
    .bind(
        sqlx::query_scalar::<_, Uuid>(
            "select id from commands where execution_id=$1 and kind='go_start'",
        )
        .bind(old_execution)
        .fetch_one(&f.pool)
        .await?,
    )
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(old_binding, REV_A);

    declare(&f, PROFILE_A, REV_B).await?;
    publish_snapshot_for(&f, PROFILE_A, REV_B).await?;

    // Пока чат не восстановлен на новой ревизии, обычные пути остаются строгими.
    let stale_input = post_input(&f, conversation, "strict-input", "нельзя").await;
    assert_eq!(
        stale_input.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&stale_input.body)
    );
    assert_eq!(
        stale_input.json::<Value>()["error"]["details"]["reason"],
        "go_declaration_changed"
    );
    let stale_settings = patch_settings(
        &f,
        conversation,
        "strict-settings",
        json!({"effort":"high"}),
    )
    .await;
    assert_eq!(
        stale_settings.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&stale_settings.body)
    );
    assert_eq!(
        stale_settings.json::<Value>()["error"]["details"]["reason"],
        "go_declaration_changed"
    );
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        inputs, 0,
        "strict paths must not create work on a rotated declaration"
    );

    stop_execution(&f, old_execution).await?;
    let resumed = resume(&f, conversation, "rotate-resume").await;
    assert_eq!(
        resumed.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&resumed.body)
    );
    let resumed: Value = resumed.json();
    let new_execution: Uuid = serde_json::from_value(resumed["execution_id"].clone())?;
    assert_ne!(
        new_execution, old_execution,
        "old execution must not be reused"
    );

    let (account, profile, revision, account_revision, catalog_generation): (
        String,
        Uuid,
        Uuid,
        i64,
        i64,
    ) = sqlx::query_as(
        "select account, profile_id, binding_revision, account_revision, catalog_generation
           from go_execution_bindings where execution_id=$1",
    )
    .bind(new_execution)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (account.as_str(), profile, revision),
        (ACCOUNT, PROFILE_A, REV_B)
    );
    assert!(account_revision > old_account_revision);
    assert!(catalog_generation > old_catalog_generation);

    let (chat_account, chat_profile, chat_revision): (String, Uuid, Uuid) = sqlx::query_as(
        "select account, profile_id, current_binding_revision from go_chat_bindings
          where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (chat_account.as_str(), chat_profile, chat_revision),
        (ACCOUNT, PROFILE_A, REV_B)
    );
    let old = sqlx::query_as::<_, (String, Uuid, Uuid, i64)>(
        "select account, profile_id, binding_revision, account_revision
           from go_execution_bindings where execution_id=$1",
    )
    .bind(old_execution)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        old,
        (ACCOUNT.into(), PROFILE_A, REV_A, old_account_revision)
    );

    let (new_start_command, new_start_revision): (Uuid, Uuid) = sqlx::query_as(
        "select c.id, b.binding_revision
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.conversation_id=$1 and c.execution_id=$2 and c.kind='go_start'",
    )
    .bind(conversation)
    .bind(new_execution)
    .fetch_one(&f.pool)
    .await?;
    assert_ne!(new_start_command, old_start_command);
    assert_eq!(new_start_revision, REV_B);
    let new_generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(new_execution)
        .fetch_one(&f.pool)
        .await?;
    let old_generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(old_execution)
        .fetch_one(&f.pool)
        .await?;
    assert!(new_generation > old_generation);
    Ok(())
}

#[tokio::test]
async fn owner_resume_rotation_rejects_wrong_identity() -> TestResult {
    let f = fixture().await?;
    let (conversation, old_execution) = create_named(&f, "create-wrong-identity").await?;
    stop_execution(&f, old_execution).await?;
    declare(&f, PROFILE_B, REV_B).await?;
    publish_snapshot_for(&f, PROFILE_B, REV_B).await?;

    let refused = resume(&f, conversation, "wrong-identity-resume").await;
    assert_eq!(
        refused.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert_eq!(
        refused.json::<Value>()["error"]["details"]["reason"],
        "go_declaration_changed"
    );
    assert_eq!(execution_count(&f, conversation).await?, 1);
    let (profile, revision): (Uuid, Uuid) = sqlx::query_as(
        "select profile_id, current_binding_revision from go_chat_bindings
          where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!((profile, revision), (PROFILE_A, REV_A));
    Ok(())
}

#[tokio::test]
async fn owner_resume_rotation_rejects_stale_poll() -> TestResult {
    let f = fixture().await?;
    let (conversation, old_execution) = create_named(&f, "create-stale-poll").await?;
    stop_execution(&f, old_execution).await?;
    declare(&f, PROFILE_A, REV_B).await?;

    // Новое объявление без опроса новой ревизии не разрешает восстановление.
    let without_new_poll = resume(&f, conversation, "resume-old-poll").await;
    assert_eq!(
        without_new_poll.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&without_new_poll.body)
    );
    assert_eq!(execution_count(&f, conversation).await?, 1);

    publish_snapshot_for(&f, PROFILE_A, REV_B).await?;
    let old = Utc::now() - ChronoDuration::minutes(30);
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=$3, hub_received_at=$3
          where owner_id=$1 and account=$2",
    )
    .bind(f.owner)
    .bind(ACCOUNT)
    .bind(old)
    .execute(&f.pool)
    .await?;
    let stale = resume(&f, conversation, "resume-stale-poll").await;
    assert_eq!(
        stale.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&stale.body)
    );
    assert_eq!(
        stale.json::<Value>()["error"]["details"]["reason"],
        "go_quota_blocked"
    );
    assert_eq!(execution_count(&f, conversation).await?, 1);
    let revision: Uuid = sqlx::query_scalar(
        "select current_binding_revision from go_chat_bindings where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(revision, REV_A);
    Ok(())
}

#[tokio::test]
async fn owner_resume_rotation_blocks_unresolved_old_command() -> TestResult {
    let f = fixture().await?;
    let (conversation, old_execution) = create_named(&f, "create-old-command").await?;
    let input = post_input(&f, conversation, "pending-old-command", "ждёт").await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let input: Value = input.json();
    let command_id: Uuid = serde_json::from_value(input["command_id"].clone())?;
    stop_execution(&f, old_execution).await?;
    declare(&f, PROFILE_A, REV_B).await?;
    publish_snapshot_for(&f, PROFILE_A, REV_B).await?;

    let refused = resume(&f, conversation, "resume-pending-old").await;
    assert_eq!(
        refused.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert_eq!(
        refused.json::<Value>()["error"]["details"]["reason"],
        "go_rotation_blocked"
    );
    assert_eq!(execution_count(&f, conversation).await?, 1);
    let (state, binding_revision, delivery): (String, Uuid, String) = sqlx::query_as(
        "select i.state, b.binding_revision, c.delivery_state
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (state.as_str(), binding_revision, delivery.as_str()),
        ("queued", REV_A, "held")
    );
    Ok(())
}

#[tokio::test]
async fn owner_resume_rotation_blocks_unresolved_old_assignment() -> TestResult {
    let f = fixture().await?;
    let (conversation, old_execution) = create_named(&f, "create-old-assignment").await?;
    let input = post_input(&f, conversation, "active-old-assignment", "идёт").await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let input: Value = input.json();
    let command_id: Uuid = serde_json::from_value(input["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == command_id
    ));
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&f.pool, command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    stop_execution(&f, old_execution).await?;
    declare(&f, PROFILE_A, REV_B).await?;
    publish_snapshot_for(&f, PROFILE_A, REV_B).await?;

    let refused = resume(&f, conversation, "resume-active-old").await;
    assert_eq!(
        refused.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert_eq!(
        refused.json::<Value>()["error"]["details"]["reason"],
        "go_rotation_blocked"
    );
    assert_eq!(execution_count(&f, conversation).await?, 1);
    let assignment: (String, Uuid) = sqlx::query_as(
        "select a.state, b.binding_revision
           from quota_turn_assignments a
           join go_command_bindings b on b.command_id=a.turn_id
          where a.turn_id=$1",
    )
    .bind(command_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(assignment, ("active".into(), REV_A));
    Ok(())
}

#[tokio::test]
async fn pending_model_only_change_after_queue_rejects_stale_input_and_preserves_settings()
-> TestResult {
    let f = fixture().await?;
    let (conversation, _execution) = create_named(&f, "create-model-queue").await?;
    let input = post_input(&f, conversation, "queue-paid", "старый ход").await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let input: Value = input.json();
    let input_id: Uuid = serde_json::from_value(input["input_id"].clone())?;
    let command_id: Uuid = serde_json::from_value(input["command_id"].clone())?;
    let revision_before: i64 =
        sqlx::query_scalar("select settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;

    let changed = patch_settings(
        &f,
        conversation,
        "model-only-after-queue",
        json!({"model": MODEL_ALT}),
    )
    .await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let (model, effort, pending, revision_after): (String, String, Value, i64) = sqlx::query_as(
        "select model, effort, pending_settings, settings_rev
           from conversations where id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(effort, "medium");
    assert_eq!(pending, json!({"model": MODEL_ALT}));
    assert!(revision_after > revision_before);

    let outcome = dispatch(&f, conversation).await?;
    assert!(
        matches!(
            outcome,
            DispatchOutcome::Blocked(ref reasons)
                if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
        ),
        "{outcome:?}"
    );
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(input_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(state, "rejected");
    assert_eq!(reject_reason.as_deref(), Some("source_revision_changed"));
    let (delivery_state, attempt, binding_model, result): (String, i32, String, Option<Value>) =
        sqlx::query_as(
            "select c.delivery_state, c.dispatch_attempt, b.model, c.result
               from commands c join go_command_bindings b on b.command_id=c.id
              where c.id=$1",
        )
        .bind(command_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(delivery_state, "completed");
    assert_eq!(attempt, 0);
    assert_eq!(
        binding_model, MODEL_PAID,
        "stale command must not be rebound"
    );
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        Some("source_revision_changed")
    );
    assert_eq!(slot_name(&f, conversation).await?, "free");
    assert_eq!(active_workload(&f, conversation).await?, 0);
    let assignment: Option<(String,)> =
        sqlx::query_as("select state from quota_turn_assignments where turn_id=$1")
            .bind(command_id)
            .fetch_optional(&f.pool)
            .await?;
    assert_eq!(assignment, Some(("cancelled".into(),)));
    let (model, pending, revision_final): (String, Value, i64) = sqlx::query_as(
        "select model, pending_settings, settings_rev from conversations where id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(pending, json!({"model": MODEL_ALT}));
    assert_eq!(revision_final, revision_after);

    // Новый ввод под новыми настройками получает собственную привязку и проходит выдачу.
    let next = post_input(&f, conversation, "queue-alt", "новый ход").await;
    assert_eq!(
        next.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&next.body)
    );
    let next: Value = next.json();
    let next_command: Uuid = serde_json::from_value(next["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == next_command
    ));
    let next_binding: (String, String, Value) = sqlx::query_as(
        "select b.model, b.pricing, c.payload->'settings'
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(next_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        next_binding,
        (MODEL_ALT.into(), "paid".into(), json!({"model": MODEL_ALT}))
    );
    assert!(claim_named(&f, next_command).await?);
    Ok(())
}

#[tokio::test]
async fn pending_model_only_change_between_dispatch_and_claim_settles_unissued_delivery()
-> TestResult {
    let f = fixture().await?;
    let (conversation, _execution) = create_named(&f, "create-model-dispatched").await?;
    let input = post_input(&f, conversation, "dispatched-paid", "старый ход").await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let input: Value = input.json();
    let input_id: Uuid = serde_json::from_value(input["input_id"].clone())?;
    let command_id: Uuid = serde_json::from_value(input["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == command_id
    ));
    assert_eq!(slot_name(&f, conversation).await?, "dispatching");
    assert_eq!(active_workload(&f, conversation).await?, 1);

    let changed = patch_settings(
        &f,
        conversation,
        "model-only-dispatched",
        json!({"model": MODEL_ALT}),
    )
    .await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let (model, pending, revision_after): (String, Value, i64) = sqlx::query_as(
        "select model, pending_settings, settings_rev from conversations where id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(model, MODEL_PAID);
    assert_eq!(pending, json!({"model": MODEL_ALT}));

    assert!(
        !claim_named(&f, command_id).await?,
        "stale unissued delivery must not be claimed"
    );
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(input_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(state, "rejected");
    assert_eq!(reject_reason.as_deref(), Some("source_revision_changed"));
    let (delivery_state, binding_model, claimed_at): (String, String, Option<DateTime<Utc>>) =
        sqlx::query_as(
            "select c.delivery_state, b.model, c.dispatch_claimed_at
               from commands c join go_command_bindings b on b.command_id=c.id
              where c.id=$1",
        )
        .bind(command_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(delivery_state, "completed");
    assert_eq!(
        binding_model, MODEL_PAID,
        "stale command must not be rebound"
    );
    assert_eq!(claimed_at, None);
    let assignment: Option<(String,)> =
        sqlx::query_as("select state from quota_turn_assignments where turn_id=$1")
            .bind(command_id)
            .fetch_optional(&f.pool)
            .await?;
    assert!(
        assignment
            .as_ref()
            .is_none_or(|(state,)| state == "cancelled"),
        "unissued stale assignment must not stay active: {assignment:?}"
    );
    assert_eq!(slot_name(&f, conversation).await?, "free");
    assert_eq!(active_workload(&f, conversation).await?, 0);
    let (pending, revision_final): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(pending, json!({"model": MODEL_ALT}));
    assert_eq!(revision_final, revision_after);

    // Освобождённый слот принимает новый ввод с сохранёнными настройками.
    let next = post_input(&f, conversation, "dispatched-alt", "новый ход").await;
    assert_eq!(
        next.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&next.body)
    );
    let next: Value = next.json();
    let next_command: Uuid = serde_json::from_value(next["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == next_command
    ));
    assert!(claim_named(&f, next_command).await?);
    Ok(())
}

#[tokio::test]
async fn pending_model_change_does_not_erase_already_claimed_delivery() -> TestResult {
    let f = fixture().await?;
    let (conversation, _execution) = create_named(&f, "create-model-claimed").await?;
    let input = post_input(&f, conversation, "claimed-paid", "уже захвачен").await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let input: Value = input.json();
    let input_id: Uuid = serde_json::from_value(input["input_id"].clone())?;
    let command_id: Uuid = serde_json::from_value(input["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == command_id
    ));
    assert!(
        claim_named(&f, command_id).await?,
        "positive control: unissued delivery claims before settings change"
    );
    let claimed_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(command_id)
            .fetch_one(&f.pool)
            .await?;
    assert!(claimed_at.is_some());

    let changed = patch_settings(
        &f,
        conversation,
        "model-only-claimed",
        json!({"model": MODEL_ALT}),
    )
    .await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    assert!(
        !claim_named(&f, command_id).await?,
        "changed pending model must not resend the claimed command"
    );
    let (input_state, command_state, binding_model, still_claimed, claimed_now): (
        String,
        String,
        String,
        Option<DateTime<Utc>>,
        bool,
    ) = sqlx::query_as(
        "select i.state, c.delivery_state, b.model, c.dispatch_claimed_at,
                c.dispatch_claimed_at = $2
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.id=$1",
    )
    .bind(input_id)
    .bind(claimed_at)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(input_state, "dispatched");
    assert_eq!(command_state, "pending");
    assert_eq!(binding_model, MODEL_PAID);
    assert!(still_claimed.is_some());
    assert!(claimed_now, "settlement must not rewrite a claimed attempt");
    let assignment: (String,) =
        sqlx::query_as("select state from quota_turn_assignments where turn_id=$1")
            .bind(command_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(assignment.0, "assigned");
    assert_eq!(slot_name(&f, conversation).await?, "dispatching");
    Ok(())
}

#[tokio::test]
async fn pending_model_revert_keeps_new_settings_and_rejects_both_queued_stale_inputs() -> TestResult
{
    let f = fixture().await?;
    let (conversation, _execution) = create_named(&f, "create-revert-queued").await?;
    let changed = patch_settings(
        &f,
        conversation,
        "pending-alt-high",
        json!({"model": MODEL_ALT, "effort": "high"}),
    )
    .await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let (pending, revision_before): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(pending, json!({"model": MODEL_ALT, "effort": "high"}));

    let first = post_input(&f, conversation, "stale-queued-one", "первый").await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let first: Value = first.json();
    let first_input: Uuid = serde_json::from_value(first["input_id"].clone())?;
    let first_command: Uuid = serde_json::from_value(first["command_id"].clone())?;
    let second = post_input(&f, conversation, "stale-queued-two", "второй").await;
    assert_eq!(
        second.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&second.body)
    );
    let second: Value = second.json();
    let second_input: Uuid = serde_json::from_value(second["input_id"].clone())?;
    let second_command: Uuid = serde_json::from_value(second["command_id"].clone())?;
    for command in [first_command, second_command] {
        let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
            .bind(command)
            .fetch_one(&f.pool)
            .await?;
        assert_eq!(
            payload["settings"],
            json!({"model": MODEL_ALT, "effort": "high"}),
            "{payload}"
        );
        assert_eq!(payload["settings_rev"], json!(revision_before));
    }

    let back = patch_settings(
        &f,
        conversation,
        "revert-model-keep-high",
        json!({"model": MODEL_PAID}),
    )
    .await;
    assert_eq!(
        back.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&back.body)
    );
    let (pending, revision_after): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(pending, json!({"effort": "high"}));
    assert!(revision_after > revision_before);

    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Blocked(ref reasons)
            if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
    ));
    let (pending, revision_kept): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        pending,
        json!({"effort": "high"}),
        "rejecting one stale input must not restore the old pending model"
    );
    assert_eq!(revision_kept, revision_after);
    let (state, binding_model): (String, String) = sqlx::query_as(
        "select i.state, b.model
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.id=$1",
    )
    .bind(first_input)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (state.as_str(), binding_model.as_str()),
        ("rejected", MODEL_ALT)
    );

    assert!(
        matches!(
            dispatch(&f, conversation).await?,
            DispatchOutcome::Blocked(ref reasons)
                if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
        ),
        "the second stale input must also be rejected before dispatch"
    );
    let (state, binding_model): (String, String) = sqlx::query_as(
        "select i.state, b.model
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.id=$1",
    )
    .bind(second_input)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (state.as_str(), binding_model.as_str()),
        ("rejected", MODEL_ALT)
    );
    let (pending, revision_after_both, model, effort): (Value, i64, String, String) =
        sqlx::query_as(
            "select pending_settings, settings_rev, model, effort
               from conversations where id=$1",
        )
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        pending,
        json!({"effort": "high"}),
        "rejecting both stale inputs must keep the requested high effort and no old model"
    );
    assert_eq!(revision_after_both, revision_after);
    assert_eq!((model.as_str(), effort.as_str()), (MODEL_PAID, "medium"));
    assert_eq!(slot_name(&f, conversation).await?, "free");
    assert_eq!(active_workload(&f, conversation).await?, 0);
    let accepted_stale: i64 =
        sqlx::query_scalar("select count(*) from inputs where id = any($1) and state='accepted'")
            .bind(vec![first_input, second_input])
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(accepted_stale, 0);

    let fresh = post_input(&f, conversation, "fresh-after-queued-revert", "новый").await;
    assert_eq!(
        fresh.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&fresh.body)
    );
    let fresh: Value = fresh.json();
    let fresh_command: Uuid = serde_json::from_value(fresh["command_id"].clone())?;
    let (binding_model, pricing, settings): (String, String, Value) = sqlx::query_as(
        "select b.model, b.pricing, c.payload->'settings'
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(fresh_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (binding_model.as_str(), pricing.as_str(), settings),
        (MODEL_PAID, "paid", json!({"effort": "high"}))
    );
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == fresh_command
    ));
    assert!(claim_named(&f, fresh_command).await?);
    Ok(())
}

#[tokio::test]
async fn pending_model_revert_settles_dispatched_stale_input_without_retargeting_queued_sibling()
-> TestResult {
    let f = fixture().await?;
    let (conversation, _execution) = create_named(&f, "create-revert-dispatched").await?;
    let changed = patch_settings(
        &f,
        conversation,
        "pending-alt-high-dispatched",
        json!({"model": MODEL_ALT, "effort": "high"}),
    )
    .await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let revision_before: i64 =
        sqlx::query_scalar("select settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    let first = post_input(&f, conversation, "stale-dispatched-one", "первый").await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let first: Value = first.json();
    let first_input: Uuid = serde_json::from_value(first["input_id"].clone())?;
    let first_command: Uuid = serde_json::from_value(first["command_id"].clone())?;
    let second = post_input(&f, conversation, "stale-dispatched-two", "второй").await;
    assert_eq!(
        second.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&second.body)
    );
    let second: Value = second.json();
    let second_input: Uuid = serde_json::from_value(second["input_id"].clone())?;
    let second_command: Uuid = serde_json::from_value(second["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == first_command
    ));
    assert_eq!(slot_name(&f, conversation).await?, "dispatching");

    let back = patch_settings(
        &f,
        conversation,
        "revert-dispatched-keep-high",
        json!({"model": MODEL_PAID}),
    )
    .await;
    assert_eq!(
        back.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&back.body)
    );
    let (pending, revision_after, model, effort): (Value, i64, String, String) = sqlx::query_as(
        "select pending_settings, settings_rev, model, effort
               from conversations where id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        pending,
        json!({"effort": "high"}),
        "settling the dispatched stale input must not restore the old pending model"
    );
    assert!(revision_after > revision_before);
    assert_eq!((model.as_str(), effort.as_str()), (MODEL_PAID, "medium"));
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(first_input)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(state, "rejected");
    assert_eq!(reject_reason.as_deref(), Some("source_revision_changed"));
    let (delivery_state, attempt, binding_model, result, claimed_at): (
        String,
        i32,
        String,
        Option<Value>,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "select c.delivery_state, c.dispatch_attempt, b.model, c.result, c.dispatch_claimed_at
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(first_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(delivery_state, "completed");
    assert_eq!(attempt, 1);
    assert_eq!(binding_model, MODEL_ALT);
    assert_eq!(claimed_at, None);
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        Some("source_revision_changed")
    );
    let assignment: Option<(String,)> =
        sqlx::query_as("select state from quota_turn_assignments where turn_id=$1")
            .bind(first_command)
            .fetch_optional(&f.pool)
            .await?;
    assert_eq!(assignment, Some(("cancelled".into(),)));
    assert_eq!(slot_name(&f, conversation).await?, "free");

    assert!(
        matches!(
            dispatch(&f, conversation).await?,
            DispatchOutcome::Blocked(ref reasons)
                if reasons.contains(&BlockReason::NamedBinding("declaration_changed"))
        ),
        "the queued sibling must be rejected instead of being sent to the old model"
    );
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(second_input)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(state, "rejected");
    assert_eq!(reject_reason.as_deref(), Some("source_revision_changed"));
    let binding_model: String = sqlx::query_scalar(
        "select b.model from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(second_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(binding_model, MODEL_ALT);
    let (pending, revision_both): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        pending,
        json!({"effort": "high"}),
        "rejecting the second stale input must keep the requested high effort"
    );
    assert_eq!(revision_both, revision_after);
    assert_eq!(slot_name(&f, conversation).await?, "free");
    assert_eq!(active_workload(&f, conversation).await?, 0);

    let fresh = post_input(&f, conversation, "fresh-after-dispatched-revert", "новый").await;
    assert_eq!(
        fresh.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&fresh.body)
    );
    let fresh: Value = fresh.json();
    let fresh_command: Uuid = serde_json::from_value(fresh["command_id"].clone())?;
    let (binding_model, pricing, settings): (String, String, Value) = sqlx::query_as(
        "select b.model, b.pricing, c.payload->'settings'
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(fresh_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (binding_model.as_str(), pricing.as_str(), settings),
        (MODEL_PAID, "paid", json!({"effort": "high"}))
    );
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == fresh_command
    ));
    assert!(claim_named(&f, fresh_command).await?);
    Ok(())
}

#[tokio::test]
async fn released_unclaimed_delivery_settles_after_pending_model_change_and_frees_slot()
-> TestResult {
    let f = fixture().await?;
    let (conversation, _execution) = create_named(&f, "create-released-claimed").await?;
    let input = post_input(&f, conversation, "released-stale", "старый ход").await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let input: Value = input.json();
    let input_id: Uuid = serde_json::from_value(input["input_id"].clone())?;
    let command_id: Uuid = serde_json::from_value(input["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == command_id
    ));
    assert_eq!(slot_name(&f, conversation).await?, "dispatching");
    assert_eq!(active_workload(&f, conversation).await?, 1);
    assert!(
        claim_named(&f, command_id).await?,
        "positive control: first claim succeeds before settings change"
    );
    let claimed_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(command_id)
            .fetch_one(&f.pool)
            .await?;
    assert!(claimed_at.is_some());

    let changed = patch_settings(
        &f,
        conversation,
        "model-only-while-claimed",
        json!({"model": MODEL_ALT}),
    )
    .await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let (pending, revision_after): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(pending, json!({"model": MODEL_ALT}));
    let (state, delivery_state, binding_model, still_claimed): (
        String,
        String,
        String,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "select i.state, c.delivery_state, b.model, c.dispatch_claimed_at
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.id=$1",
    )
    .bind(input_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (
            state.as_str(),
            delivery_state.as_str(),
            binding_model.as_str()
        ),
        ("dispatched", "pending", MODEL_PAID)
    );
    assert_eq!(still_claimed, claimed_at);
    assert_eq!(slot_name(&f, conversation).await?, "dispatching");
    assert_eq!(active_workload(&f, conversation).await?, 1);

    let row = command_row(&f.pool, command_id).await?;
    outbox::test_release_claim(&f.pool, &row).await;
    assert!(
        !claim_named(&f, command_id).await?,
        "definitively unsent stale delivery must not be claimed"
    );
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(input_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(state, "rejected");
    assert_eq!(reject_reason.as_deref(), Some("source_revision_changed"));
    let (delivery_state, binding_model, result, claimed_after): (
        String,
        String,
        Option<Value>,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "select c.delivery_state, b.model, c.result, c.dispatch_claimed_at
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(delivery_state, "completed");
    assert_eq!(
        binding_model, MODEL_PAID,
        "released command must not be rebound"
    );
    assert_eq!(claimed_after, None);
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        Some("source_revision_changed")
    );
    let assignment: Option<(String,)> =
        sqlx::query_as("select state from quota_turn_assignments where turn_id=$1")
            .bind(command_id)
            .fetch_optional(&f.pool)
            .await?;
    assert_eq!(assignment, Some(("cancelled".into(),)));
    assert_eq!(slot_name(&f, conversation).await?, "free");
    assert_eq!(active_workload(&f, conversation).await?, 0);
    let (pending, revision_final): (Value, i64) =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(pending, json!({"model": MODEL_ALT}));
    assert_eq!(revision_final, revision_after);

    let fresh = post_input(&f, conversation, "fresh-after-release", "новый ход").await;
    assert_eq!(
        fresh.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&fresh.body)
    );
    let fresh: Value = fresh.json();
    let fresh_command: Uuid = serde_json::from_value(fresh["command_id"].clone())?;
    let (binding_model, pricing): (String, String) = sqlx::query_as(
        "select b.model, b.pricing
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(fresh_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (binding_model.as_str(), pricing.as_str()),
        (MODEL_ALT, "paid")
    );
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == fresh_command
    ));
    assert!(
        claim_named(&f, fresh_command).await?,
        "fresh B input must progress once the released stale delivery is settled"
    );
    Ok(())
}

#[tokio::test]
async fn uncertain_delivered_work_is_not_settled_after_model_change_and_release_claim() -> TestResult
{
    let f = fixture().await?;
    let (conversation, _execution) = create_named(&f, "create-uncertain-delivery").await?;
    let input = post_input(&f, conversation, "uncertain-stale", "неясный ход").await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let input: Value = input.json();
    let input_id: Uuid = serde_json::from_value(input["input_id"].clone())?;
    let command_id: Uuid = serde_json::from_value(input["command_id"].clone())?;
    assert!(matches!(
        dispatch(&f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == command_id
    ));
    assert!(claim_named(&f, command_id).await?);
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(&f.pool, command_id, 1, receipt, Uuid::now_v7()).await?;
    }

    let changed = patch_settings(
        &f,
        conversation,
        "model-only-uncertain",
        json!({"model": MODEL_ALT}),
    )
    .await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let row = command_row(&f.pool, command_id).await?;
    outbox::test_release_claim(&f.pool, &row).await;
    assert!(!claim_named(&f, command_id).await?);

    let (input_state, command_state, binding_model, result): (
        String,
        String,
        String,
        Option<Value>,
    ) = sqlx::query_as(
        "select i.state, c.delivery_state, b.model, c.result
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.id=$1",
    )
    .bind(input_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(input_state, "acceptance_unconfirmed");
    assert_eq!(command_state, "completed");
    assert_eq!(
        binding_model, MODEL_PAID,
        "uncertain work must not be rebound"
    );
    assert_eq!(
        result
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str),
        None,
        "uncertain work must not be rewritten with a pre-transmission rejection"
    );
    let assignment: Option<(String,)> =
        sqlx::query_as("select state from quota_turn_assignments where turn_id=$1")
            .bind(command_id)
            .fetch_optional(&f.pool)
            .await?;
    assert_eq!(assignment, Some(("uncertain".into(),)));
    let (pending, model, effort): (Value, String, String) =
        sqlx::query_as("select pending_settings, model, effort from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(pending, json!({"model": MODEL_ALT}));
    assert_eq!((model.as_str(), effort.as_str()), (MODEL_PAID, "medium"));
    Ok(())
}

async fn run_effective_sibling_flow(
    f: &Fixture,
    key_prefix: &str,
    patch: Value,
    expected_settings: Value,
    expected_effort: &str,
) -> TestResult {
    let (conversation, execution_id) = create_named(f, &format!("{key_prefix}-create")).await?;
    let changed = patch_settings(f, conversation, &format!("{key_prefix}-patch"), patch).await;
    assert_eq!(
        changed.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let first = post_input(f, conversation, &format!("{key_prefix}-first"), "первый").await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let first: Value = first.json();
    let first_input: Uuid = serde_json::from_value(first["input_id"].clone())?;
    let first_command: Uuid = serde_json::from_value(first["command_id"].clone())?;
    let second = post_input(f, conversation, &format!("{key_prefix}-second"), "второй").await;
    assert_eq!(
        second.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&second.body)
    );
    let second: Value = second.json();
    let second_input: Uuid = serde_json::from_value(second["input_id"].clone())?;
    let second_command: Uuid = serde_json::from_value(second["command_id"].clone())?;
    for command in [first_command, second_command] {
        let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
            .bind(command)
            .fetch_one(&f.pool)
            .await?;
        assert_eq!(payload["settings"], expected_settings, "{payload}");
    }

    assert!(matches!(
        dispatch(f, conversation).await?,
        DispatchOutcome::Dispatched { command_id: actual, .. } if actual == first_command
    ));
    assert!(
        claim_named(f, first_command).await?,
        "first sibling must claim before acceptance"
    );
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&f.pool, first_command, 1, receipt, Uuid::now_v7()).await?;
    }
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(model, MODEL_ALT, "acceptance must promote the target model");
    assert_eq!(effort, expected_effort);
    assert_eq!(
        pending,
        json!({}),
        "acceptance must remove the promoted pending choice"
    );
    let first_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(first_input)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(first_state, "accepted");
    let second_before_dispatch: (String, String, Value) = sqlx::query_as(
        "select i.state, b.model, c.payload->'settings'
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.id=$1",
    )
    .bind(second_input)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        second_before_dispatch,
        ("queued".into(), MODEL_ALT.into(), expected_settings.clone())
    );

    apply_run_finished(&f.pool, execution_id, first_command, Uuid::now_v7()).await?;
    {
        let mut tx = canterlot_hub::db::begin(&f.pool).await?;
        canterlot_hub::quota_turns::complete_turn_in_tx(
            &mut tx,
            f.owner,
            first_command,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
    }
    let first_assignment: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(first_command)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(first_assignment, ("completed".into(), Some(1)));
    assert_eq!(slot_name(f, conversation).await?, "free");

    assert!(
        matches!(
            dispatch(f, conversation).await?,
            DispatchOutcome::Dispatched { command_id: actual, .. } if actual == second_command
        ),
        "the second compatible sibling must dispatch after the first accepted its identical target"
    );
    assert!(
        claim_named(f, second_command).await?,
        "the second compatible sibling must remain claimable"
    );
    let (state, reject_reason): (String, Option<String>) =
        sqlx::query_as("select state, reject_reason from inputs where id=$1")
            .bind(second_input)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!((state.as_str(), reject_reason), ("dispatched", None));
    let (delivery_state, binding_model, pricing, payload_settings, claimed_at): (
        String,
        String,
        String,
        Value,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "select c.delivery_state, b.model, b.pricing, c.payload->'settings',
                c.dispatch_claimed_at
           from commands c join go_command_bindings b on b.command_id=c.id
          where c.id=$1",
    )
    .bind(second_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(delivery_state, "pending");
    assert_eq!(binding_model, MODEL_ALT);
    assert_eq!(pricing, "paid");
    assert_eq!(payload_settings, expected_settings);
    assert!(claimed_at.is_some());
    let second_assignment: (String, String) =
        sqlx::query_as("select state, account from quota_turn_assignments where turn_id=$1")
            .bind(second_command)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(second_assignment, ("assigned".into(), ACCOUNT.into()));
    assert_eq!(slot_name(f, conversation).await?, "dispatching");
    assert_eq!(active_workload(f, conversation).await?, 1);
    let (model, effort, pending): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        (model.as_str(), effort.as_str()),
        (MODEL_ALT, expected_effort)
    );
    assert_eq!(pending, json!({}));
    Ok(())
}

#[tokio::test]
async fn accepted_model_only_sibling_remains_dispatchable_and_claimable() -> TestResult {
    let f = fixture().await?;
    run_effective_sibling_flow(
        &f,
        "model-only-siblings",
        json!({"model": MODEL_ALT}),
        json!({"model": MODEL_ALT}),
        "medium",
    )
    .await
}

#[tokio::test]
async fn accepted_model_and_effort_siblings_remain_dispatchable_and_claimable() -> TestResult {
    let f = fixture().await?;
    run_effective_sibling_flow(
        &f,
        "model-high-siblings",
        json!({"model": MODEL_ALT, "effort": "high"}),
        json!({"model": MODEL_ALT, "effort": "high"}),
        "high",
    )
    .await
}
