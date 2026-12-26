//! Владельческий HTTP-чат именованных профилей OpenCode Go: создание без
//! выдуманного первого сообщения, отправка ввода, смена модели/усилия,
//! перезапуск и честные квитанции подтверждения. Стенд поднимает настоящий
//! роутер поверх синтетической PostgreSQL и настроенного NamedAuthority.

#[path = "go_owner_chat/wake_owner_lock.rs"]
mod wake_owner_lock;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    config::{HubTimers, PriceConfig},
    go_declarations::{self, DeclarationOutcome},
    go_named::NamedAuthority,
    go_policy::PolicyNamedAuthority,
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
        RecordedPollReply,
    },
    http::{self, AppState},
    ingest::{Ingest, IngestOutcome, JournalKind},
    pricing::PriceBook,
    session::Registry,
    session_tools::routing::{self, Candidate, Policy, TaskType},
    testkit::{self, TestClient},
};
use canterlot_proto::{
    go_declarations::SCHEMA_VERSION,
    worker::v1::{
        CommandRejected, GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel,
        GoSourceDeclaration, GoSourceState, GoUsagePollResult, GoUsagePollSuccess,
        GoUsagePollWindow, GoUsageWindowStatus, JournalRecord, JournalRecords, RecordBody,
        record_body,
    },
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::PgPool;
use tempfile::TempDir;
use uuid::Uuid;

const ACC_A: &str = "go-primary";
const ACC_B: &str = "go-second";
const MODEL_PAID: &str = "opencode-go/test-paid";
const MODEL_FREE: &str = "opencode-go/test-free";
const PROFILE_A: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0001);
const PROFILE_B: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0002);
const REV_A: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0011);
const REV_B: Uuid = Uuid::from_u128(0x4730_0000_0000_7000_8000_0000_0000_0012);

fn at(seconds: i64) -> DateTime<Utc> {
    Utc::now() - ChronoDuration::seconds(60) + ChronoDuration::seconds(seconds)
}

fn profile_for(account: &str) -> Uuid {
    match account {
        ACC_A => PROFILE_A,
        ACC_B => PROFILE_B,
        other => panic!("unknown synthetic account {other}"),
    }
}

fn revision_for(account: &str) -> Uuid {
    match account {
        ACC_A => REV_A,
        ACC_B => REV_B,
        other => panic!("unknown synthetic account {other}"),
    }
}

fn price_book() -> PriceBook {
    let mut overrides = BTreeMap::new();
    overrides.insert(
        MODEL_PAID.to_owned(),
        PriceConfig {
            input: 1.0,
            output: 2.0,
            cache_read: Some(0.1),
            cache_write: None,
        },
    );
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

struct Fixture {
    pool: PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    credential: Vec<u8>,
    client: TestClient,
    registry: Registry,
    _session: testkit::FakeSession,
    _dir: TempDir,
}

impl Fixture {
    fn path(&self, suffix: &str) -> String {
        format!("/api/v1/conversations{suffix}")
    }

    async fn create(&self, key: &str, body: Value) -> testkit::TestResponse {
        self.client
            .send(Method::POST, &self.path(""), Some(key), Some(body))
            .await
    }
}

async fn fixture(
    accounts: &[&str],
    harnesses: &[&str],
    policy_candidates: Vec<Candidate>,
) -> Result<Fixture, Box<dyn std::error::Error + Send + Sync>> {
    fixture_with_release(accounts, harnesses, policy_candidates, true).await
}

async fn fixture_with_release(
    accounts: &[&str],
    harnesses: &[&str],
    policy_candidates: Vec<Candidate>,
    release_go_execution: bool,
) -> Result<Fixture, Box<dyn std::error::Error + Send + Sync>> {
    let pool = testkit::db().await;
    let (mut deps, dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let restore = deps.installation.restore_generation;
    let authority: Arc<dyn NamedAuthority> = Arc::new(PolicyNamedAuthority::new(price_book()));
    let registry = Registry::new(HubTimers::default()).with_named_authority(authority);
    deps.registry = registry.clone();
    let state = if release_go_execution {
        AppState::new(deps)
    } else {
        AppState::new(deps).with_go_off_for_tests()
    };
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'go-owner-test')")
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
    for harness in harnesses {
        let provider = if *harness == "opencode" {
            "opencode"
        } else {
            "pi"
        };
        sqlx::query(
            "insert into machine_harnesses
               (machine_id,harness,provider,title,settings_midsession,permission_modes,
                models,settings_midsession_effort,account,auth_required)
             values($1,$2,$3,$2,true,$4,'[]'::jsonb,true,'owner',$5)
             on conflict (machine_id,harness) do update set
               provider=excluded.provider, permission_modes=excluded.permission_modes,
               models='[]'::jsonb, account='owner', auth_required=excluded.auth_required",
        )
        .bind(machine)
        .bind(*harness)
        .bind(provider)
        .bind(&modes)
        .bind(json!([
            {"provider": "opencode-go", "reason": "logged_out"},
            {"provider": "opencode", "reason": "logged_out"}
        ]))
        .execute(&pool)
        .await?;
    }
    let mut whitelist = Vec::new();
    for harness in harnesses {
        for model in [MODEL_PAID, MODEL_FREE] {
            whitelist.push(json!({"harness": harness, "model": model}));
        }
    }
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
                candidates: policy_candidates,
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
    let source_states = accounts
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
            let models = if *account == ACC_B && *harness == "opencode" {
                continue;
            } else {
                vec![
                    GoLaunchModel {
                        model: MODEL_PAID.to_owned(),
                        efforts: vec!["medium".into(), "high".into()],
                        default_effort: "medium".into(),
                    },
                    GoLaunchModel {
                        model: MODEL_FREE.to_owned(),
                        efforts: vec!["low".into()],
                        default_effort: "low".into(),
                    },
                ]
            };
            launches.push(GoLaunchDeclaration {
                harness: (*harness).to_owned(),
                account: (*account).to_owned(),
                profile_id: profile_for(account).to_string(),
                binding_revision: revision_for(account).to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: models.iter().map(|model| model.model.clone()).collect(),
                model_details: models,
            });
        }
    }
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        connection,
        restore,
        true,
        Some(&GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: source_states,
            launches,
        }),
        at(0),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    for account in accounts {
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
        .bind(*account)
        .bind(at(0))
        .bind(Uuid::now_v7())
        .bind(machine)
        .execute(&pool)
        .await?;
        publish_snapshot(&pool, owner, machine, connection, restore, account).await?;
    }
    let client = TestClient::in_process(http::router(state.clone())).as_owner();
    Ok(Fixture {
        pool,
        owner,
        machine,
        connection,
        restore,
        credential,
        client,
        registry,
        _session: session,
        _dir: dir,
    })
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

    async fn set_auto(
        &self,
        account: &str,
        auto: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut tx = canterlot_hub::db::begin(&self.pool).await?;
        let current =
            canterlot_hub::go_policy::load_account_permissions_in_tx(&mut tx, self.owner, account)
                .await?;
        canterlot_hub::go_policy::save_account_permissions_in_tx(
            &mut tx,
            self.owner,
            account,
            auto,
            current.delegates_allowed,
            current.revision,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn publish_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    account: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let started_at = at(0);
    publish_snapshot_with_times(
        pool,
        owner,
        machine,
        connection,
        restore,
        account,
        started_at,
        started_at + ChronoDuration::seconds(6),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn publish_snapshot_with_times(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    account: &str,
    started_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let authenticated = AuthenticatedConnection {
        machine_id: machine,
        connection_id: connection,
    };
    {
        let mut tx = canterlot_hub::db::begin(pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            account,
            PollSource {
                machine_id: machine,
                profile_id: profile_for(account),
                binding_revision: revision_for(account),
            },
            started_at,
        )
        .await?;
        sqlx::query(
            "update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2",
        )
        .bind(owner)
        .bind(account)
        .execute(&mut *tx)
        .await?;
        go_usage::request_poll_in_tx(&mut tx, owner, account, started_at).await?;
        tx.commit().await?;
    }
    let started = {
        let mut tx = canterlot_hub::db::begin(pool).await?;
        let started = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: owner,
                account: account.to_owned(),
                connection: authenticated,
                restore_generation: restore,
                reply_deadline: started_at + ChronoDuration::minutes(1),
            },
            started_at,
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
    let fetched = received_at.min(started_at + ChronoDuration::seconds(2));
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
    let mut tx = canterlot_hub::db::begin(pool).await?;
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: authenticated,
            restore_generation: restore,
            hub_received_at: received_at,
            next_due_at: started_at + ChronoDuration::minutes(5),
        },
        &reply,
    )
    .await?;
    assert!(matches!(recorded, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}

fn candidate(harness: &str, model: &str, intent: Option<Value>) -> Candidate {
    Candidate {
        harness: harness.to_owned(),
        model: model.to_owned(),
        effort: Some("medium".into()),
        levels: None,
        preset: None,
        nudge: None,
        exclude_workdirs: Vec::new(),
        watchdog_minutes: None,
        go_intent: intent.map(|value| serde_json::from_value(value).unwrap()),
    }
}

fn create_body(machine: Uuid, harness: &str, model: &str, effort: &str, intent: Value) -> Value {
    json!({
        "machine_id": machine,
        "harness": harness,
        "workdir": "/tmp/w",
        "model": model,
        "effort": effort,
        "permission_mode": "bypass",
        "instruction_profile": "clean",
        "start": true,
        "go_intent": intent
    })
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

fn journal_batch(journal_id: Uuid, bodies: Vec<record_body::Body>) -> JournalRecords {
    JournalRecords {
        journal_id: journal_id.to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| JournalRecord {
                seq: index as u64 + 1,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

async fn ingest_journal(
    f: &Fixture,
    kind: JournalKind,
    bodies: Vec<record_body::Body>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let count = bodies.len() as u64;
    let outcome = Ingest::new(f.pool.clone())
        .apply_batch(
            f.machine,
            &f.credential,
            kind,
            &journal_batch(Uuid::now_v7(), bodies),
        )
        .await?;
    assert_eq!(
        outcome,
        IngestOutcome::Committed { up_to_seq: count },
        "worker journal was not committed"
    );
    Ok(())
}

async fn ingest_execution_states_at_generation(
    f: &Fixture,
    execution_id: Uuid,
    generation: i64,
    states: &[(&str, &str)],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ingest_journal(
        f,
        JournalKind::Sj,
        states
            .iter()
            .map(|(state, outcome)| execution_state_fact(execution_id, generation, state, outcome))
            .collect(),
    )
    .await
}

async fn ingest_execution_states(
    f: &Fixture,
    execution_id: Uuid,
    states: &[(&str, &str)],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&f.pool)
        .await?;
    ingest_execution_states_at_generation(f, execution_id, generation, states).await
}

async fn confirm_go_start(
    f: &Fixture,
    execution_id: Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ingest_execution_states(f, execution_id, &[("starting", ""), ("running", "")]).await
}

async fn reject_go_start(
    f: &Fixture,
    execution_id: Uuid,
    dispatch_attempt: u32,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let command_id: Uuid =
        sqlx::query_scalar("select id from commands where execution_id=$1 and kind='go_start'")
            .bind(execution_id)
            .fetch_one(&f.pool)
            .await?;
    ingest_journal(
        f,
        JournalKind::Cj,
        vec![record_body::Body::CommandRejected(CommandRejected {
            command_id: command_id.to_string(),
            dispatch_attempt,
            reason: "start_rejected".into(),
        })],
    )
    .await
}

async fn owner_input_counts(
    f: &Fixture,
    conversation_id: Uuid,
) -> Result<(i64, i64, i64), Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_as(
        "select (select count(*) from inputs where conversation_id=$1),
                (select count(*) from commands where conversation_id=$1 and kind='go_input'),
                (select count(*) from quota_turn_assignments where conversation_id=$1)",
    )
    .bind(conversation_id)
    .fetch_one(&f.pool)
    .await?)
}

#[tokio::test]
async fn owner_creates_named_chat_without_message_and_reports_assigned_account()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-create-named",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    assert_eq!(body["go_account"], ACC_A, "{body}");
    assert_eq!(body["go_confirmed"], false, "{body}");
    let conversation: Uuid = serde_json::from_value(body["conversation_id"].clone())?;
    let execution_id: Uuid = serde_json::from_value(body["execution"]["execution_id"].clone())?;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        inputs, 0,
        "start:true must not manufacture an empty first message"
    );
    let (account, harness, profile, binding_revision): (String, String, Uuid, Uuid) =
        sqlx::query_as(
            "select account,harness,profile_id,current_binding_revision from go_chat_bindings
          where conversation_id=$1",
        )
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        (
            account.as_str(),
            harness.as_str(),
            profile,
            binding_revision
        ),
        (ACC_A, "opencode", PROFILE_A, REV_A)
    );
    let (kind, started): (String, bool) = sqlx::query_as(
        "select kind, coalesce(result->>'started'='true', false) from commands where execution_id=$1 and kind='go_start'",
    )
    .bind(execution_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!((kind.as_str(), started), ("go_start", false));

    for path in [
        format!("/api/v1/conversations/{conversation}"),
        format!("/api/v1/conversations/{conversation}/snapshot?history_limit=10"),
    ] {
        let view = f.client.send(Method::GET, &path, None, None).await;
        assert_eq!(view.status.as_u16(), 200, "{path}");
        let value: Value = view.json();
        let detail = if path.ends_with("snapshot?history_limit=10") {
            &value["data"]["detail"]
        } else {
            &value
        };
        assert_eq!(detail["go_account"], ACC_A, "{path}: {value}");
        assert_eq!(detail["go_confirmed"], false, "{path}: {value}");
    }
    let list = f
        .client
        .send(Method::GET, "/api/v1/conversations", None, None)
        .await;
    assert_eq!(list.status.as_u16(), 200);
    let list: Value = list.json();
    let item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(conversation))
        .expect("created item");
    assert_eq!(item["go_account"], ACC_A, "{item}");
    assert_eq!(item["go_confirmed"], false, "{item}");
    let snap = f
        .client
        .send(Method::GET, "/api/v1/snapshot/conversations", None, None)
        .await;
    assert_eq!(snap.status.as_u16(), 200);
    let snap: Value = snap.json();
    let item = snap["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(conversation))
        .expect("snapshot item");
    assert_eq!(item["go_account"], ACC_A, "{item}");
    assert_eq!(item["go_confirmed"], false, "{item}");
    let created_event: Option<Value> = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='conversation_created'",
    )
    .bind(conversation)
    .fetch_optional(&f.pool)
    .await?;
    let created_event = created_event.expect("conversation_created event");
    assert_eq!(created_event["go_account"], ACC_A, "{created_event}");

    confirm_go_start(&f, execution_id).await?;
    let detail = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}"),
            None,
            None,
        )
        .await;
    let detail: Value = detail.json();
    assert_eq!(detail["go_account"], ACC_A, "{detail}");
    assert_eq!(detail["go_confirmed"], true, "{detail}");
    let conversation_scope = format!("conversation:{conversation}");
    let list_scope = format!("owner:{}:conversations", f.owner);
    let running_event: Option<Value> = sqlx::query_scalar(
        "select payload from events
          where conversation_id=$1 and scope=$2 and kind='execution_state_changed'
            and payload->>'state'='running'",
    )
    .bind(conversation)
    .bind(&conversation_scope)
    .fetch_optional(&f.pool)
    .await?;
    let running_event = running_event.expect("running execution state event");
    assert_eq!(running_event["go_account"], ACC_A, "{running_event}");
    assert_eq!(
        running_event["go_confirmed"], true,
        "the running event must see the completed start receipt: {running_event}"
    );
    let false_running: i64 = sqlx::query_scalar(
        "select count(*) from events
          where conversation_id=$1 and kind='execution_state_changed'
            and payload->>'state'='running'
            and (payload->>'go_confirmed') is distinct from 'true'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(false_running, 0, "no false running state event may survive");
    let updates: i64 = sqlx::query_scalar(
        "select count(*) from events
          where conversation_id=$1 and scope=$2 and kind='conversation_updated'
            and payload->>'go_account'=$3 and payload->>'go_confirmed'='true'",
    )
    .bind(conversation)
    .bind(&conversation_scope)
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        updates, 1,
        "confirmation must be emitted once in the conversation scope"
    );
    let list_updates: i64 = sqlx::query_scalar(
        "select count(*) from events
          where conversation_id=$1 and scope=$2 and kind='conversation_updated'
            and payload->>'go_account'=$3 and payload->>'go_confirmed'='true'",
    )
    .bind(conversation)
    .bind(&list_scope)
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        list_updates, 1,
        "confirmation must be emitted once in the conversations scope"
    );

    let first = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-first-after-real-start"),
            Some(json!({"content":[{"type":"text","text":"первый"}]})),
        )
        .await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let first: Value = first.json();
    assert_eq!(first["go_account"], ACC_A, "{first}");
    assert_eq!(first["go_confirmed"], true, "{first}");
    let first_command: Uuid = first["command_id"]
        .as_str()
        .ok_or("first command")?
        .parse()?;
    let starts: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='go_start'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(starts, 1, "first submit must not start a second execution");
    let assignments: Vec<(String, String, String)> = sqlx::query_as(
        "select state,billing,account from quota_turn_assignments where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_all(&f.pool)
    .await?;
    assert_eq!(
        assignments,
        vec![("assigned".into(), "paid".into(), ACC_A.into())]
    );
    let gate = canterlot_hub::delivery::dispatch::GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec![
            "pilot_v1".into(),
            "instructions_v1".into(),
            "go_execution_v1".into(),
            "send_now_v1".into(),
        ],
    };
    let dispatched = canterlot_hub::delivery::dispatch::dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate.clone(),
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            canterlot_hub::delivery::dispatch::DispatchOutcome::Dispatched {
                command_id,
                execution_id: id,
                attempt: 1,
                ..
            } if command_id == first_command && id == execution_id
        ),
        "{dispatched:?}"
    );
    let commands_before: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='go_input'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    let assignments_before: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    let again = canterlot_hub::delivery::dispatch::dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate,
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        !matches!(
            again,
            canterlot_hub::delivery::dispatch::DispatchOutcome::Dispatched { .. }
        ),
        "an already dispatched input must not be dispatched twice: {again:?}"
    );
    let commands_after: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='go_input'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    let assignments_after: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        (commands_after, assignments_after),
        (commands_before, assignments_before)
    );
    Ok(())
}

#[tokio::test]
async fn owner_named_send_and_settings_stay_on_binding_without_ambient_login()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-create-send",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let conversation: Uuid = response.json::<Value>()["conversation_id"]
        .as_str()
        .ok_or("conversation id")?
        .parse()?;
    let execution_id: Uuid = response.json::<Value>()["execution"]["execution_id"]
        .as_str()
        .ok_or("execution id")?
        .parse()?;
    confirm_go_start(&f, execution_id).await?;

    let input = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-first-input"),
            Some(json!({"content":[{"type":"text","text":"привет"}]})),
        )
        .await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    let submitted: Value = input.json();
    assert_eq!(submitted["go_account"], ACC_A, "{submitted}");
    assert_eq!(submitted["go_confirmed"], true, "{submitted}");
    let (kind, account, model, pricing): (String, String, String, String) = sqlx::query_as(
        "select c.kind,b.account,b.model,b.pricing
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.conversation_id=$1 and c.kind='go_input'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (
            kind.as_str(),
            account.as_str(),
            model.as_str(),
            pricing.as_str()
        ),
        ("go_input", ACC_A, MODEL_PAID, "paid")
    );
    let starts: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='go_start'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(starts, 1, "owner send must not start a second execution");
    let assignments: Vec<(String, String, String)> = sqlx::query_as(
        "select state,billing,account from quota_turn_assignments where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_all(&f.pool)
    .await?;
    assert_eq!(
        assignments.len(),
        1,
        "only the owner input is a paid turn: {assignments:?}"
    );
    assert_eq!(
        assignments[0],
        ("assigned".into(), "paid".into(), ACC_A.into())
    );

    let patch = f
        .client
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{conversation}/settings"),
            Some("owner-settings-model-effort"),
            Some(json!({"model": MODEL_FREE, "effort": "low"})),
        )
        .await;
    assert_eq!(
        patch.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&patch.body)
    );
    let settings: Value = patch.json();
    assert_eq!(settings["pending"]["model"], MODEL_FREE, "{settings}");
    assert_eq!(settings["pending"]["effort"], "low", "{settings}");
    let bad = f
        .client
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{conversation}/settings"),
            Some("owner-settings-bad-effort"),
            Some(json!({"model": MODEL_PAID, "effort": "low"})),
        )
        .await;
    assert_eq!(
        bad.status.as_u16(),
        422,
        "{}",
        String::from_utf8_lossy(&bad.body)
    );
    let next = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-second-input"),
            Some(json!({"content":[{"type":"text","text":"дальше"}]})),
        )
        .await;
    assert_eq!(
        next.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&next.body)
    );
    let (model, pricing, settings_payload): (String, String, Value) = sqlx::query_as(
        "select b.model,b.pricing,c.payload->'settings'
           from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.conversation_id=$1 and i.idempotency_key='owner-second-input'
          order by i.input_seq desc limit 1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!((model.as_str(), pricing.as_str()), (MODEL_FREE, "free"));
    assert_eq!(
        settings_payload,
        json!({"model": MODEL_FREE, "effort": "low"}),
        "{settings_payload}"
    );
    Ok(())
}

#[tokio::test]
async fn owner_named_resume_restarts_same_profile_and_checks_capability()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-create-resume",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    let conversation: Uuid = body["conversation_id"].as_str().ok_or("id")?.parse()?;
    let execution_id: Uuid = body["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    confirm_go_start(&f, execution_id).await?;
    ingest_execution_states(
        &f,
        execution_id,
        &[("stopping", ""), ("stopped", "user_stop")],
    )
    .await?;
    let resumed = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/resume"),
            Some("owner-resume"),
            Some(json!({"continue_queue": false})),
        )
        .await;
    assert_eq!(
        resumed.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&resumed.body)
    );
    let resumed: Value = resumed.json();
    let new_execution: Uuid = resumed["execution_id"]
        .as_str()
        .ok_or("new execution")?
        .parse()?;
    let (account, profile, revision): (String, Uuid, Uuid) = sqlx::query_as(
        "select account,profile_id,binding_revision from go_execution_bindings where execution_id=$1",
    )
    .bind(new_execution)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (account.as_str(), profile, revision),
        (ACC_A, PROFILE_A, REV_A)
    );
    let starts: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='go_start'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(starts, 2, "resume must create a bound go_start");

    // Старый воркер без go_execution_v1 не должен получить именованный старт.
    let old_state = {
        let (mut deps, dir) =
            testkit::test_app_deps(f.pool.clone(), testkit::test_http_config(), None).await;
        deps.registry = Registry::new(HubTimers::default())
            .with_named_authority(Arc::new(PolicyNamedAuthority::new(price_book())));
        let state = AppState::new(deps).with_go_execution_for_tests();
        std::mem::forget(dir);
        state
    };
    let _old_session = testkit::fake_session(
        &old_state.registry,
        f.machine,
        &["pilot_v1", "instructions_v1"],
        true,
    );
    let old_client = TestClient::in_process(http::router(old_state)).as_owner();
    let refused = old_client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/resume"),
            Some("owner-resume-old-worker"),
            Some(json!({"continue_queue": false})),
        )
        .await;
    assert_eq!(
        refused.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert_eq!(
        refused.json::<Value>()["error"]["code"],
        "capability_missing"
    );
    Ok(())
}

async fn resume_with_queue_decision(
    f: &Fixture,
    conversation: Uuid,
    key: &str,
    continue_queue: bool,
) -> testkit::TestResponse {
    f.client
        .send(
            Method::POST,
            &f.path(&format!("/{conversation}/resume")),
            Some(key),
            Some(json!({"continue_queue": continue_queue})),
        )
        .await
}

#[tokio::test]
async fn owner_named_pi_resume_and_continue_recovers_stopped_paid_turn()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use canterlot_hub::{
        delivery::dispatch::{DispatchOutcome, GateInputs, dispatch_next_with_named_context},
        limits::Window,
        quota_identity::QuotaPair,
        quota_store::{EpisodeKind, close_active_episode_in_tx, ensure_active_episode_in_tx},
    };
    use canterlot_proto::worker::v1::{
        InputAccepted, JournalOpened, LimitReached, LimitWindow, RunEnd, RunFinished,
        record_body::Body,
    };

    let f = fixture(&[ACC_A], &["pi"], vec![candidate("pi", MODEL_PAID, None)]).await?;
    let created = f
        .create(
            "pi-resume-create",
            create_body(
                f.machine,
                "pi",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    let created: Value = created.json();
    let conversation: Uuid = created["conversation_id"]
        .as_str()
        .ok_or("conversation")?
        .parse()?;
    let old_execution: Uuid = created["execution"]["execution_id"]
        .as_str()
        .ok_or("execution")?
        .parse()?;
    let generation = created["execution"]["generation"]
        .as_u64()
        .ok_or("generation")?;
    confirm_go_start(&f, old_execution).await?;
    let first = f
        .client
        .send(
            Method::POST,
            &f.path(&format!("/{conversation}/inputs")),
            Some("pi-first"),
            Some(json!({"content":[{"type":"text","text":"synthetic first input"}]})),
        )
        .await;
    assert_eq!(first.status.as_u16(), 201, "{:?}", first.body);
    let command = first.json::<Value>()["command_id"]
        .as_str()
        .ok_or("first command")?
        .to_owned();
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec![
            "pilot_v1".into(),
            "instructions_v1".into(),
            "go_execution_v1".into(),
        ],
    };
    let dispatched = dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate.clone(),
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    let DispatchOutcome::Dispatched { attempt, .. } = dispatched else {
        panic!("first input must dispatch: {dispatched:?}");
    };
    let follow_up = f
        .client
        .send(
            Method::POST,
            &f.path(&format!("/{conversation}/inputs")),
            Some("pi-followup"),
            Some(json!({"content":[{"type":"text","text":"synthetic queued input"}]})),
        )
        .await;
    assert_eq!(follow_up.status.as_u16(), 201, "{:?}", follow_up.body);
    let follow_up: Uuid = follow_up.json::<Value>()["command_id"]
        .as_str()
        .ok_or("follow-up command")?
        .parse()?;
    ingest_journal(
        &f,
        JournalKind::Sj,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: old_execution.to_string(),
                generation,
                supervisor_protocol_version: 1,
            }),
            Body::InputAccepted(InputAccepted {
                command_id: command.clone(),
                dispatch_attempt: u32::try_from(attempt)?,
                machine_time_ms: 100,
                fork_cut: None,
            }),
            Body::LimitReached(LimitReached {
                execution_id: old_execution.to_string(),
                provider: "pi".into(),
                window: LimitWindow::FiveHour as i32,
                resets_at_ms: 0,
                input_command_id: command.clone(),
                account: "owner".into(),
                model: String::new(),
            }),
            Body::RunFinished(RunFinished {
                execution_id: old_execution.to_string(),
                input_command_id: command,
                machine_time_ms: 1200,
                duration_ms: 1000,
                end: RunEnd::Failed as i32,
                error_category: "rate_limit".into(),
                ..Default::default()
            }),
        ],
    )
    .await?;
    let stop = f
        .client
        .send(
            Method::POST,
            &f.path(&format!("/{conversation}/stop")),
            Some("pi-stop"),
            Some(json!({"force": false})),
        )
        .await;
    assert_eq!(stop.status.as_u16(), 200, "{:?}", stop.body);
    ingest_execution_states(
        &f,
        old_execution,
        &[("stopping", ""), ("stopped", "user_stop")],
    )
    .await?;

    let footprint = "select q.pause_reasons,
            (select count(*) from go_pi_manual_pauses where conversation_id=$1),
            (select count(*) from executions where conversation_id=$1),
            (select count(*) from events where conversation_id=$1),
            (select count(*) from scheduled_jobs where conversation_id=$1 and kind='wake')
         from queue_state q where q.conversation_id=$1";
    type Footprint = (Value, i64, i64, i64, i64);
    let baseline: Footprint = sqlx::query_as(footprint)
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert!(baseline.0.as_array().is_some_and(|pauses| {
        pauses.iter().any(|pause| pause["reason"] == "user_stop")
            && pauses
                .iter()
                .any(|pause| pause["reason"] == "limit_reached" && pause["resets_at"].is_null())
    }));
    assert_eq!((baseline.1, baseline.2, baseline.4), (1, 1, 0));
    let no_proof =
        resume_with_queue_decision(&f, conversation, "pi-resume-after-proof", true).await;
    assert_eq!(no_proof.status.as_u16(), 409, "{:?}", no_proof.body);
    assert_eq!(
        sqlx::query_as::<_, Footprint>(footprint)
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?,
        baseline
    );
    let proof_at = Utc::now();
    publish_snapshot_with_times(
        &f.pool,
        f.owner,
        f.machine,
        f.connection,
        f.restore,
        ACC_A,
        proof_at,
        proof_at,
    )
    .await?;
    let pending_refusals: i64 = sqlx::query_scalar(
        "select count(*) from go_pi_manual_refusals where owner_id=$1 and account=$2",
    )
    .bind(f.owner)
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        pending_refusals, 0,
        "the current named reading resolves the pair restriction"
    );
    assert_eq!(
        sqlx::query_as::<_, Footprint>(footprint)
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?,
        baseline
    );
    let without_continue =
        resume_with_queue_decision(&f, conversation, "pi-resume-keep-paused", false).await;
    assert_eq!(
        without_continue.status.as_u16(),
        409,
        "{:?}",
        without_continue.body
    );
    assert_eq!(
        sqlx::query_as::<_, Footprint>(footprint)
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?,
        baseline
    );

    let sibling = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let sibling_pause = json!([{"reason":"limit_reached","provider":"opencode","account":ACC_A,"window":"five_hour"}]);
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(sibling)
        .bind(&sibling_pause)
        .execute(&f.pool)
        .await?;
    let sibling_denies =
        resume_with_queue_decision(&f, conversation, "pi-resume-after-proof", true).await;
    assert_eq!(
        sibling_denies.status.as_u16(),
        409,
        "{:?}",
        sibling_denies.body
    );
    assert_eq!(
        sqlx::query_as::<_, Footprint>(footprint)
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?,
        baseline
    );
    assert_eq!(
        sqlx::query_scalar::<_, Value>(
            "select pause_reasons from queue_state where conversation_id=$1"
        )
        .bind(sibling)
        .fetch_one(&f.pool)
        .await?,
        sibling_pause
    );
    sqlx::query("update queue_state set pause_reasons='[]'::jsonb where conversation_id=$1")
        .bind(sibling)
        .execute(&f.pool)
        .await?;

    let pair = QuotaPair::new("opencode", ACC_A)?;
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    go_usage::lock_poll_pair_in_tx(&mut tx, f.owner, ACC_A).await?;
    let timed = ensure_active_episode_in_tx(
        &mut tx,
        f.owner,
        &pair,
        EpisodeKind::Quota,
        Window::Weekly,
        Some(Utc::now() + ChronoDuration::days(1)),
        Utc::now(),
    )
    .await?;
    tx.commit().await?;
    let timed_denies =
        resume_with_queue_decision(&f, conversation, "pi-resume-after-proof", true).await;
    assert_eq!(timed_denies.status.as_u16(), 409, "{:?}", timed_denies.body);
    assert_eq!(
        sqlx::query_as::<_, Footprint>(footprint)
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?,
        baseline
    );
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    go_usage::lock_poll_pair_in_tx(&mut tx, f.owner, ACC_A).await?;
    assert!(
        canterlot_hub::quota_store::episode_in_tx(&mut tx, f.owner, timed.id)
            .await?
            .unwrap()
            .active
    );
    assert!(
        close_active_episode_in_tx(
            &mut tx,
            f.owner,
            &pair,
            EpisodeKind::Quota,
            Window::Weekly,
            Utc::now(),
        )
        .await?
    );
    tx.commit().await?;

    let resumed = resume_with_queue_decision(&f, conversation, "pi-resume-after-proof", true).await;
    assert_eq!(
        resumed.status.as_u16(),
        201,
        "Resume and Continue must admit the recovered Pi chat: {:?}",
        String::from_utf8_lossy(&resumed.body)
    );
    let started: Value = resumed.json();
    let execution: Uuid = started["execution_id"]
        .as_str()
        .ok_or("resumed execution")?
        .parse()?;
    assert_ne!(execution, old_execution);
    let replay = resume_with_queue_decision(&f, conversation, "pi-resume-after-proof", true).await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(replay.json::<Value>(), started);
    let after: Footprint = sqlx::query_as(footprint)
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!((after.0, after.1, after.2, after.4), (json!([]), 0, 2, 0));
    let ordered: bool = sqlx::query_scalar(
        "select q.scope_seq < e.scope_seq from events q join events e using(conversation_id)
          where q.conversation_id=$1 and q.kind='queue_resumed'
            and e.kind='execution_state_changed' and e.execution_id=$2 and e.payload->>'state'='created'",
    )
    .bind(conversation).bind(execution).fetch_one(&f.pool).await?;
    assert!(
        ordered,
        "Continue and start must be published in their mutation order"
    );
    confirm_go_start(&f, execution).await?;
    let paid = dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate,
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        paid,
        DispatchOutcome::Dispatched { command_id, execution_id, .. }
            if command_id == follow_up && execution_id == execution
    ));
    Ok(())
}

#[tokio::test]
async fn owner_named_auth_bypass_is_limited_to_valid_named_profiles()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    // Старый клиент без go_intent по-прежнему требует обычный вход OpenCode.
    let legacy = f
        .create(
            "legacy-auth",
            json!({
                "machine_id": f.machine,
                "harness": "opencode",
                "workdir": "/tmp/w",
                "model": MODEL_PAID,
                "effort": "medium",
                "permission_mode": "bypass",
                "start": true
            }),
        )
        .await;
    assert_eq!(
        legacy.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&legacy.body)
    );
    assert_eq!(
        legacy.json::<Value>()["error"]["code"],
        "harness_auth_required"
    );
    // Намерение у не-Go модели отклоняется.
    let non_go = f
        .create(
            "non-go-intent",
            create_body(
                f.machine,
                "opencode",
                "opencode/legacy",
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        non_go.status.as_u16(),
        400,
        "{}",
        String::from_utf8_lossy(&non_go.body)
    );
    assert_eq!(
        non_go.json::<Value>()["error"]["details"]["field"],
        "go_intent"
    );
    // Валидный именованный профиль эту пометку игнорирует.
    let named = f
        .create(
            "named-auth-ok",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        named.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&named.body)
    );
    // Испорченное объявление профиля не даёт обход: отказ, а не запуск.
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    sqlx::query("delete from go_profile_sources where machine_id=$1 and account=$2")
        .bind(f.machine)
        .bind(ACC_A)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let stale = f
        .create(
            "named-auth-stale",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_ne!(
        stale.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&stale.body)
    );
    assert_ne!(
        stale.json::<Value>()["error"]["code"],
        "harness_auth_required"
    );
    Ok(())
}

#[tokio::test]
async fn owner_routed_candidate_and_auto_respect_rights_and_pi_only_profile()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A, ACC_B],
        &["pi", "opencode"],
        vec![candidate(
            "opencode",
            MODEL_PAID,
            Some(json!({"kind":"explicit","account":ACC_A})),
        )],
    )
    .await?;
    let routed = f
        .create(
            "owner-routed-named",
            json!({
                "machine_id": f.machine,
                "workdir": "/tmp/w",
                "permission_mode": "bypass",
                "instruction_profile": "clean",
                "start": true,
                "route": {"task_type": "routed", "level": "medium"}
            }),
        )
        .await;
    assert_eq!(
        routed.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&routed.body)
    );
    let routed: Value = routed.json();
    assert_eq!(routed["go_account"], ACC_A, "{routed}");
    let routed_id: Uuid = routed["conversation_id"]
        .as_str()
        .ok_or("routed id")?
        .parse()?;
    let routing: Value = sqlx::query_scalar("select routing from conversations where id=$1")
        .bind(routed_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(routing["go_account"], ACC_A, "{routing}");
    assert_eq!(routing["go_intent"], "explicit", "{routing}");

    f.set_auto(ACC_A, true).await?;
    f.set_auto(ACC_B, false).await?;
    let auto = f
        .create(
            "owner-auto-opencode",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"auto"}),
            ),
        )
        .await;
    assert_eq!(
        auto.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&auto.body)
    );
    assert_eq!(
        auto.json::<Value>()["go_account"],
        ACC_A,
        "Pi-only B and auto-disabled B must not be chosen"
    );
    let auto_id: Uuid = auto.json::<Value>()["conversation_id"]
        .as_str()
        .ok_or("auto id")?
        .parse()?;
    let single = f
        .create(
            "owner-auto-pi",
            create_body(
                f.machine,
                "pi",
                MODEL_PAID,
                "medium",
                json!({"kind":"auto"}),
            ),
        )
        .await;
    assert_eq!(
        single.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&single.body)
    );
    assert_eq!(
        single.json::<Value>()["go_account"],
        ACC_A,
        "only eligible Auto account must be chosen"
    );

    let explicit_b_pi = f
        .create(
            "owner-explicit-b-pi",
            create_body(
                f.machine,
                "pi",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_B}),
            ),
        )
        .await;
    assert_eq!(
        explicit_b_pi.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&explicit_b_pi.body)
    );
    assert_eq!(explicit_b_pi.json::<Value>()["go_account"], ACC_B);
    let before: i64 = sqlx::query_scalar("select count(*) from conversations")
        .fetch_one(&f.pool)
        .await?;
    let explicit_b_opencode = f
        .create(
            "owner-explicit-b-opencode",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_B}),
            ),
        )
        .await;
    assert_eq!(
        explicit_b_opencode.status.as_u16(),
        422,
        "{}",
        String::from_utf8_lossy(&explicit_b_opencode.body)
    );
    assert_eq!(
        explicit_b_opencode.json::<Value>()["error"]["code"],
        "no_executor_available"
    );
    let after: i64 = sqlx::query_scalar("select count(*) from conversations")
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        before, after,
        "refused explicit pair must not create a chat"
    );

    // Выключение Авто не подменяет закреплённую пару и не пропускает ввод.
    f.set_auto(ACC_A, false).await?;
    let input = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{auto_id}/inputs"),
            Some("auto-disabled-send"),
            Some(json!({"content":[{"type":"text","text":"нельзя"}]})),
        )
        .await;
    assert_eq!(
        input.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&input.body)
    );
    assert_eq!(
        input.json::<Value>()["error"]["details"]["reason"],
        "go_policy_refused"
    );
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(auto_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(inputs, 0);
    Ok(())
}

#[tokio::test]
async fn owner_named_replay_stale_declaration_and_attachments_fail_without_side_effects()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let body = create_body(
        f.machine,
        "opencode",
        MODEL_PAID,
        "medium",
        json!({"kind":"explicit","account":ACC_A}),
    );
    let first = f.create("create-replay", body.clone()).await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let first: Value = first.json();
    let conversation: Uuid = first["conversation_id"].as_str().ok_or("id")?.parse()?;
    let replay = f.create("create-replay", body).await;
    assert_eq!(
        replay.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&replay.body)
    );
    assert_eq!(
        replay.json::<Value>()["conversation_id"],
        json!(conversation)
    );
    let count: i64 = sqlx::query_scalar("select count(*) from conversations")
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(count, 1, "create replay must not create a second chat");
    let conflict = f
        .create(
            "create-replay",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"auto"}),
            ),
        )
        .await;
    assert_eq!(
        conflict.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&conflict.body)
    );
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );

    let attachment = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("named-attachment"),
            Some(json!({"content":[{"type":"text","text":"файл"}],"attachment_ids":[Uuid::now_v7()]})),
        )
        .await;
    assert_eq!(
        attachment.status.as_u16(),
        422,
        "{}",
        String::from_utf8_lossy(&attachment.body)
    );
    assert_eq!(
        attachment.json::<Value>()["error"]["code"],
        "attachment_unsupported"
    );
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        inputs, 0,
        "attachment must be rejected before creating input or command"
    );

    let sent = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("send-replay"),
            Some(json!({"content":[{"type":"text","text":"один"}]})),
        )
        .await;
    assert_eq!(
        sent.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&sent.body)
    );
    let sent: Value = sent.json();
    let resent = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("send-replay"),
            Some(json!({"content":[{"type":"text","text":"один"}]})),
        )
        .await;
    assert_eq!(
        resent.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&resent.body)
    );
    assert_eq!(resent.json::<Value>()["input_id"], sent["input_id"]);
    let changed = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("send-replay"),
            Some(json!({"content":[{"type":"text","text":"другой"}]})),
        )
        .await;
    assert_eq!(
        changed.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&changed.body)
    );
    let count: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(count, 1, "send replay and conflict must not add inputs");

    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    sqlx::query(
        "update go_profile_sources set binding_revision=$2 where machine_id=$1 and account=$3",
    )
    .bind(f.machine)
    .bind(REV_B)
    .bind(ACC_A)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update go_launch_declarations set binding_revision=$2 where machine_id=$1 and account=$3",
    )
    .bind(f.machine)
    .bind(REV_B)
    .bind(ACC_A)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let stale = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("stale-send"),
            Some(json!({"content":[{"type":"text","text":"устарело"}]})),
        )
        .await;
    assert_eq!(
        stale.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&stale.body)
    );
    assert_eq!(
        stale.json::<Value>()["error"]["details"]["reason"],
        "go_declaration_changed"
    );
    let count: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(count, 1, "stale declaration must not create input or turn");
    Ok(())
}

#[tokio::test]
async fn owner_named_submit_replay_keeps_original_identity_after_edit_and_declaration_change()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-edit-replay-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    let conversation: Uuid = body["conversation_id"].as_str().ok_or("id")?.parse()?;
    let execution_id: Uuid = body["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    confirm_go_start(&f, execution_id).await?;

    let original = json!({
        "content": [{"type": "text", "text": "исходный A"}],
        "go_intent": {"kind": "explicit", "account": ACC_A},
    });
    let sent = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(original.clone()),
        )
        .await;
    assert_eq!(
        sent.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&sent.body)
    );
    let sent: Value = sent.json();
    assert_eq!(sent["go_account"], ACC_A, "{sent}");
    assert_eq!(sent["go_confirmed"], true, "{sent}");
    let input_id: Uuid = sent["input_id"].as_str().ok_or("input id")?.parse()?;
    let command_id: Uuid = sent["command_id"].as_str().ok_or("command id")?.parse()?;

    let patched = f
        .client
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{conversation}/inputs/{input_id}"),
            Some("owner-edit-A-to-B"),
            Some(json!({"text": "исправленный B", "expected_revision": 1})),
        )
        .await;
    assert_eq!(
        patched.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&patched.body)
    );
    assert_eq!(patched.json::<Value>()["revision"], 2);
    let edited_content: Value = sqlx::query_scalar("select content from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        edited_content,
        json!([{"type":"text","text":"исправленный B"}])
    );
    let command_payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        command_payload["content"],
        json!([{"type":"text","text":"исправленный B"}])
    );
    let stored_before: Value =
        sqlx::query_scalar("select response from idempotency_keys where owner_id=$1 and key=$2")
            .bind(f.owner)
            .bind("owner-edit-replay-key")
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(stored_before, sent);

    let replay = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(original.clone()),
        )
        .await;
    assert_eq!(
        replay.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&replay.body)
    );
    assert_eq!(replay.json::<Value>(), sent);
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));
    let content_after_replay: Value = sqlx::query_scalar("select content from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        content_after_replay,
        json!([{"type":"text","text":"исправленный B"}]),
        "replay must not revert the owner's edit"
    );

    let conflicting = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(json!({
                "content": [{"type": "text", "text": "исправленный B"}],
                "go_intent": {"kind": "explicit", "account": ACC_A},
            })),
        )
        .await;
    assert_eq!(
        conflicting.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&conflicting.body)
    );
    assert_eq!(
        conflicting.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let changed_intent = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(json!({
                "content": [{"type": "text", "text": "исходный A"}],
                "go_intent": {"kind": "auto"},
            })),
        )
        .await;
    assert_eq!(
        changed_intent.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&changed_intent.body)
    );
    assert_eq!(
        changed_intent.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let changed_retry = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(json!({
                "content": [{"type": "text", "text": "исходный A"}],
                "go_intent": {"kind": "explicit", "account": ACC_A},
                "retry_of": Uuid::now_v7(),
            })),
        )
        .await;
    assert_eq!(
        changed_retry.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&changed_retry.body)
    );
    assert_eq!(
        changed_retry.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));

    // Идемпотентность переживает уборку общих ключей: неизменяемый отпечаток
    // хранится у ввода, а не у изменяемого содержимого или объявления.
    sqlx::query("delete from idempotency_keys where owner_id=$1 and key=$2")
        .bind(f.owner)
        .bind("owner-edit-replay-key")
        .execute(&f.pool)
        .await?;
    let after_cleanup = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(original.clone()),
        )
        .await;
    assert_eq!(
        after_cleanup.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&after_cleanup.body)
    );
    assert_eq!(after_cleanup.json::<Value>(), sent);
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));
    sqlx::query("delete from idempotency_keys where owner_id=$1 and key=$2")
        .bind(f.owner)
        .bind("owner-edit-replay-key")
        .execute(&f.pool)
        .await?;
    let after_cleanup_conflict = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(json!({
                "content": [{"type": "text", "text": "исправленный B"}],
                "go_intent": {"kind": "explicit", "account": ACC_A},
            })),
        )
        .await;
    assert_eq!(
        after_cleanup_conflict.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&after_cleanup_conflict.body)
    );
    assert_eq!(
        after_cleanup_conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));

    let gate = canterlot_hub::delivery::dispatch::GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec![
            "pilot_v1".into(),
            "instructions_v1".into(),
            "go_execution_v1".into(),
            "send_now_v1".into(),
        ],
    };
    let dispatched = canterlot_hub::delivery::dispatch::dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate,
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            canterlot_hub::delivery::dispatch::DispatchOutcome::Dispatched {
                command_id: dispatched_command,
                ..
            } if dispatched_command == command_id
        ),
        "{dispatched:?}"
    );
    let dispatched_payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        dispatched_payload["content"],
        json!([{"type":"text","text":"исправленный B"}]),
        "named dispatch must carry the edited text"
    );

    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    sqlx::query(
        "update go_profile_sources set binding_revision=$2 where machine_id=$1 and account=$3",
    )
    .bind(f.machine)
    .bind(REV_B)
    .bind(ACC_A)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update go_launch_declarations set binding_revision=$2 where machine_id=$1 and account=$3",
    )
    .bind(f.machine)
    .bind(REV_B)
    .bind(ACC_A)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let replay_after_declaration = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-key"),
            Some(original),
        )
        .await;
    assert_eq!(
        replay_after_declaration.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&replay_after_declaration.body)
    );
    assert_eq!(replay_after_declaration.json::<Value>(), sent);
    let stale = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-edit-replay-stale-new-key"),
            Some(json!({
                "content": [{"type": "text", "text": "новая попытка"}],
                "go_intent": {"kind": "explicit", "account": ACC_A},
            })),
        )
        .await;
    assert_eq!(
        stale.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&stale.body)
    );
    assert_eq!(
        stale.json::<Value>()["error"]["details"]["reason"],
        "go_declaration_changed"
    );
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));
    Ok(())
}

#[tokio::test]
async fn owner_named_confirmation_follows_worker_journal_and_clears_on_loss()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-journal-negative-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    let conversation: Uuid = body["conversation_id"].as_str().ok_or("id")?.parse()?;
    let execution_id: Uuid = body["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&f.pool)
        .await?;
    // Чужое поколение факта не подтверждает старт и ничего не меняет.
    ingest_execution_states_at_generation(
        &f,
        execution_id,
        generation + 1,
        &[("starting", ""), ("running", "")],
    )
    .await?;
    let detail: Value = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}"),
            None,
            None,
        )
        .await
        .json();
    assert_eq!(detail["go_account"], ACC_A, "{detail}");
    assert_eq!(detail["go_confirmed"], false, "{detail}");
    let true_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
            and payload->>'go_confirmed'='true'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(true_events, 0);
    let false_running: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
            and kind='execution_state_changed' and payload->>'state'='running'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(false_running, 0, "stale generation must be ignored");

    // Устаревшая попытка отказа команды тоже ничего не меняет.
    reject_go_start(&f, execution_id, 99).await?;
    let (execution_state, command_state): (String, String) = sqlx::query_as(
        "select e.state, c.delivery_state from executions e
           join commands c on c.execution_id=e.id and c.kind='go_start'
          where e.id=$1",
    )
    .bind(execution_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (execution_state.as_str(), command_state.as_str()),
        ("created", "pending")
    );

    // Настоящий отказ старта терминален и честно показывает отсутствие успеха.
    reject_go_start(&f, execution_id, 1).await?;
    let (execution_state, command_result): (String, Option<Value>) = sqlx::query_as(
        "select e.state, c.result from executions e
           join commands c on c.execution_id=e.id and c.kind='go_start'
          where e.id=$1",
    )
    .bind(execution_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(execution_state, "failed");
    assert_ne!(
        command_result.as_ref().and_then(|v| v.get("started")),
        Some(&json!(true))
    );
    for path in [
        format!("/api/v1/conversations/{conversation}"),
        format!("/api/v1/conversations/{conversation}/snapshot?history_limit=10"),
    ] {
        let view: Value = f.client.send(Method::GET, &path, None, None).await.json();
        let detail = if path.contains("snapshot") {
            &view["data"]["detail"]
        } else {
            &view
        };
        assert_eq!(detail["go_account"], ACC_A, "{path}: {view}");
        assert_eq!(detail["go_confirmed"], false, "{path}: {view}");
    }
    let list: Value = f
        .client
        .send(Method::GET, "/api/v1/conversations", None, None)
        .await
        .json();
    let item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!(conversation))
        .ok_or("conversation list item")?;
    assert_eq!(item["go_confirmed"], false, "{item}");
    let conversation_scope = format!("conversation:{conversation}");
    let failed_event: Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and scope=$2
            and kind='execution_state_changed' and payload->>'state'='failed'",
    )
    .bind(conversation)
    .bind(&conversation_scope)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(failed_event["go_account"], ACC_A, "{failed_event}");
    assert_eq!(failed_event["go_confirmed"], false, "{failed_event}");
    let failed_updates: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and scope=$2
            and kind='conversation_updated' and payload->>'go_account'=$3
            and payload->>'go_confirmed'='false'",
    )
    .bind(conversation)
    .bind(&conversation_scope)
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(failed_updates, 1);
    let false_success: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
            and payload->>'go_confirmed'='true'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(false_success, 0);

    // Подтверждённый старт теряет признак при настоящем терминальном факте.
    let confirmed = f
        .create(
            "owner-journal-confirmed-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(confirmed.status.as_u16(), 201);
    let confirmed: Value = confirmed.json();
    let confirmed_id: Uuid = confirmed["conversation_id"].as_str().ok_or("id")?.parse()?;
    let confirmed_execution: Uuid = confirmed["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    confirm_go_start(&f, confirmed_execution).await?;
    let before_loss: Value = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{confirmed_id}"),
            None,
            None,
        )
        .await
        .json();
    assert_eq!(before_loss["go_confirmed"], true, "{before_loss}");
    ingest_execution_states(
        &f,
        confirmed_execution,
        &[("stopping", ""), ("stopped", "user_stop")],
    )
    .await?;
    let after_loss: Value = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{confirmed_id}"),
            None,
            None,
        )
        .await
        .json();
    assert_eq!(after_loss["go_account"], ACC_A, "{after_loss}");
    assert_eq!(after_loss["go_confirmed"], false, "{after_loss}");
    let stopped_event: Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and scope=$2
            and kind='execution_state_changed' and payload->>'state'='stopped'",
    )
    .bind(confirmed_id)
    .bind(format!("conversation:{confirmed_id}"))
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(stopped_event["go_confirmed"], false, "{stopped_event}");
    let lost_updates: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and scope=$2
            and kind='conversation_updated' and payload->>'go_account'=$3
            and payload->>'go_confirmed'='false'",
    )
    .bind(confirmed_id)
    .bind(format!("conversation:{confirmed_id}"))
    .bind(ACC_A)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(lost_updates, 1);
    let list: Value = f
        .client
        .send(Method::GET, "/api/v1/conversations", None, None)
        .await
        .json();
    let item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!(confirmed_id))
        .ok_or("confirmed list item")?;
    assert_eq!(item["go_confirmed"], false, "{item}");
    Ok(())
}

#[tokio::test]
async fn owner_named_explicit_off_gate_blocks_owner_named_http_even_with_ready_profiles()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture_with_release(
        &[ACC_A],
        &["opencode"],
        vec![candidate(
            "opencode",
            MODEL_PAID,
            Some(json!({"kind":"explicit","account":ACC_A})),
        )],
        false,
    )
    .await?;
    let direct = f
        .create(
            "gated-direct",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        direct.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&direct.body)
    );
    assert_eq!(
        direct.json::<Value>()["error"]["code"],
        "capability_missing"
    );
    let routed = f
        .create(
            "gated-routed",
            json!({
                "machine_id": f.machine,
                "workdir": "/tmp/w",
                "permission_mode": "bypass",
                "instruction_profile": "clean",
                "start": true,
                "route": {"task_type": "routed", "level": "medium"}
            }),
        )
        .await;
    assert_eq!(
        routed.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&routed.body)
    );
    assert_eq!(
        routed.json::<Value>()["error"]["code"],
        "capability_missing"
    );
    let conversations: i64 = sqlx::query_scalar("select count(*) from conversations")
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(conversations, 0, "disabled gate must not make a chat");

    let conversation = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    sqlx::query(
        "update conversations
            set harness='opencode', model=$2, effort='medium', permission_mode='bypass',
                instruction_profile='clean', pending_settings='{}'::jsonb
          where id=$1",
    )
    .bind(conversation)
    .bind(MODEL_PAID)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "insert into go_chat_bindings
           (conversation_id, owner_id, machine_id, harness, account, profile_id,
            current_binding_revision, last_account_revision, last_catalog_generation,
            intent)
         values ($1,$2,$3,'opencode',$4,$5,$6,1,1,'explicit')",
    )
    .bind(conversation)
    .bind(f.owner)
    .bind(f.machine)
    .bind(ACC_A)
    .bind(PROFILE_A)
    .bind(REV_A)
    .execute(&f.pool)
    .await?;
    let before: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from inputs where conversation_id=$1),
                (select count(*) from commands where conversation_id=$1),
                (select count(*) from executions where conversation_id=$1)",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    let gate_cases = [
        (
            Method::POST,
            format!("/api/v1/conversations/{conversation}/inputs"),
            "gated-input",
            Some(json!({"content":[{"type":"text","text":"нельзя"}]})),
        ),
        (
            Method::POST,
            format!(
                "/api/v1/conversations/{conversation}/inputs/{}/send-now",
                Uuid::now_v7()
            ),
            "gated-send-now",
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{conversation}/executions"),
            "gated-start",
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{conversation}/resume"),
            "gated-resume",
            Some(json!({"continue_queue": false})),
        ),
        (
            Method::PATCH,
            format!("/api/v1/conversations/{conversation}/settings"),
            "gated-settings",
            Some(json!({"effort":"high"})),
        ),
    ];
    for (method, path, key, body) in gate_cases {
        let response = f.client.send(method, &path, Some(key), body).await;
        assert_eq!(
            response.status.as_u16(),
            409,
            "{path}: {}",
            String::from_utf8_lossy(&response.body)
        );
        assert_eq!(
            response.json::<Value>()["error"]["code"],
            "capability_missing",
            "{path}"
        );
    }
    let after: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from inputs where conversation_id=$1),
                (select count(*) from commands where conversation_id=$1),
                (select count(*) from executions where conversation_id=$1)",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(after, before, "disabled gate must not create work");

    // Прежний путь без go_intent не затронут выпускным рубильником.
    sqlx::query(
        "update machine_harnesses
            set models=$3::jsonb, auth_required='{}'::jsonb
          where machine_id=$1 and harness=$2",
    )
    .bind(f.machine)
    .bind("opencode")
    .bind(json!([{"id": MODEL_PAID, "title": "paid", "efforts": ["medium", "high"]}]).to_string())
    .execute(&f.pool)
    .await?;
    let legacy = f
        .create(
            "legacy-allowed",
            json!({
                "machine_id": f.machine,
                "harness": "opencode",
                "workdir": "/tmp/w",
                "model": MODEL_PAID,
                "effort": "medium",
                "permission_mode": "bypass",
                "instruction_profile": "owner",
                "start": false
            }),
        )
        .await;
    assert_eq!(
        legacy.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&legacy.body)
    );
    let legacy: Value = legacy.json();
    assert!(
        legacy.get("go_account").is_none_or(Value::is_null),
        "{legacy}"
    );
    let legacy_id: Uuid = legacy["conversation_id"]
        .as_str()
        .ok_or("legacy id")?
        .parse()?;
    let legacy_binding: i64 =
        sqlx::query_scalar("select count(*) from go_chat_bindings where conversation_id=$1")
            .bind(legacy_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(legacy_binding, 0);
    Ok(())
}

#[tokio::test]
async fn owner_named_attachment_replay_is_rejected_before_cache()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-attachment-replay-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(response.status.as_u16(), 201);
    let body: Value = response.json();
    let conversation: Uuid = body["conversation_id"].as_str().ok_or("id")?.parse()?;
    let execution_id: Uuid = body["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    confirm_go_start(&f, execution_id).await?;
    let text = json!({"content":[{"type":"text","text":"исходный текст"}]});
    let sent = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-attachment-replay-key"),
            Some(text.clone()),
        )
        .await;
    assert_eq!(sent.status.as_u16(), 201);
    let sent: Value = sent.json();
    let input_id: Uuid = sent["input_id"].as_str().ok_or("input")?.parse()?;
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));
    let with_attachment = json!({
        "content":[{"type":"text","text":"исходный текст"}],
        "attachment_ids":[Uuid::now_v7()],
    });
    let hot = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-attachment-replay-key"),
            Some(with_attachment.clone()),
        )
        .await;
    assert_eq!(
        hot.status.as_u16(),
        422,
        "{}",
        String::from_utf8_lossy(&hot.body)
    );
    assert_eq!(
        hot.json::<Value>()["error"]["code"],
        "attachment_unsupported"
    );
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));
    let content: Value = sqlx::query_scalar("select content from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(content, json!([{"type":"text","text":"исходный текст"}]));
    sqlx::query("delete from idempotency_keys where owner_id=$1 and key=$2")
        .bind(f.owner)
        .bind("owner-attachment-replay-key")
        .execute(&f.pool)
        .await?;
    let after_expiry = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-attachment-replay-key"),
            Some(with_attachment),
        )
        .await;
    assert_eq!(
        after_expiry.status.as_u16(),
        422,
        "{}",
        String::from_utf8_lossy(&after_expiry.body)
    );
    assert_eq!(
        after_expiry.json::<Value>()["error"]["code"],
        "attachment_unsupported"
    );
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));
    let replay_text = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("owner-attachment-replay-key"),
            Some(text),
        )
        .await;
    assert_eq!(replay_text.status.as_u16(), 201);
    assert_eq!(replay_text.json::<Value>(), sent);
    assert_eq!(owner_input_counts(&f, conversation).await?, (1, 1, 1));
    Ok(())
}

#[tokio::test]
async fn owner_named_invalid_worker_transition_does_not_confirm_and_later_valid_fact_retries()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-invalid-transition-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(response.status.as_u16(), 201);
    let body: Value = response.json();
    let conversation: Uuid = body["conversation_id"].as_str().ok_or("id")?.parse()?;
    let execution_id: Uuid = body["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    let command_id: Uuid = body["execution"]["command_id"]
        .as_str()
        .ok_or("command")?
        .parse()?;
    ingest_execution_states(
        &f,
        execution_id,
        &[("starting", ""), ("running", "invalid_outcome")],
    )
    .await?;
    let execution_state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(execution_state, "starting");
    let (delivery_state, result): (String, Option<Value>) =
        sqlx::query_as("select delivery_state, result from commands where id=$1")
            .bind(command_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(delivery_state, "pending");
    assert!(result.is_none());
    let detail: Value = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}"),
            None,
            None,
        )
        .await
        .json();
    assert_eq!(detail["go_confirmed"], false, "{detail}");
    let false_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
            and payload->>'go_confirmed'='true'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(false_events, 0);
    let rejected: i64 = sqlx::query_scalar(
        "select count(*) from events where execution_id=$1 and kind='execution_fact_rejected'",
    )
    .bind(execution_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(rejected, 1);

    ingest_execution_states(&f, execution_id, &[("running", "")]).await?;
    let (delivery_state, result): (String, Option<Value>) =
        sqlx::query_as("select delivery_state, result from commands where id=$1")
            .bind(command_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(delivery_state, "completed");
    assert_eq!(result, Some(json!({"started": true})));
    let detail: Value = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}"),
            None,
            None,
        )
        .await
        .json();
    assert_eq!(detail["go_confirmed"], true, "{detail}");
    let running_event: Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='execution_state_changed'
            and payload->>'state'='running'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(running_event["go_confirmed"], true, "{running_event}");
    Ok(())
}

#[tokio::test]
async fn owner_named_reclaim_without_receipt_does_not_confirm()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "owner-reclaim-no-receipt-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(response.status.as_u16(), 201);
    let body: Value = response.json();
    let conversation: Uuid = body["conversation_id"].as_str().ok_or("id")?.parse()?;
    let execution_id: Uuid = body["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&f.pool)
        .await?;
    let command_id: Uuid = body["execution"]["command_id"]
        .as_str()
        .ok_or("command")?
        .parse()?;
    ingest_execution_states(&f, execution_id, &[("starting", "")]).await?;
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    canterlot_hub::executions::set_state_in_tx(
        &mut tx,
        execution_id,
        canterlot_hub::model::ExecutionState::OwnerLost,
        None,
        Uuid::now_v7(),
    )
    .await?;
    let pending_result: Option<Value> =
        sqlx::query_scalar("select result from commands where id=$1")
            .bind(command_id)
            .fetch_one(&mut *tx)
            .await?;
    assert!(
        pending_result.is_none(),
        "owner_lost setup must leave go_start pending"
    );
    tx.commit().await?;
    // История событий истекла: reclaim_target вернёт running по умолчанию.
    sqlx::query("delete from events where execution_id=$1")
        .bind(execution_id)
        .execute(&f.pool)
        .await?;
    sqlx::query(
        "insert into journal_cursors
           (machine_id, journal_id, kind, committed_seq, execution_id, closed)
         values ($1,$2,'sj',0,$3,false)",
    )
    .bind(f.machine)
    .bind(Uuid::now_v7())
    .bind(execution_id)
    .execute(&f.pool)
    .await?;
    ingest_journal(
        &f,
        JournalKind::Cj,
        vec![execution_state_fact(
            execution_id,
            generation,
            "running",
            canterlot_proto::OWNER_RECLAIMED,
        )],
    )
    .await?;
    let state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(execution_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(state, "running");
    let result: Option<Value> = sqlx::query_scalar("select result from commands where id=$1")
        .bind(command_id)
        .fetch_one(&f.pool)
        .await?;
    assert_ne!(
        result.as_ref().and_then(|value| value.get("started")),
        Some(&json!(true)),
        "reclaim without a worker start receipt must not confirm the start: {result:?}"
    );
    let detail: Value = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}"),
            None,
            None,
        )
        .await
        .json();
    assert_eq!(detail["go_confirmed"], false, "{detail}");
    let true_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
            and payload->>'go_confirmed'='true'",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(true_events, 0);
    Ok(())
}

#[tokio::test]
async fn owner_named_steer_and_retry_stay_on_turn_binding()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "steer-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    let conversation: Uuid = body["conversation_id"].as_str().ok_or("id")?.parse()?;
    let execution_id: Uuid = body["execution"]["execution_id"]
        .as_str()
        .ok_or("exec")?
        .parse()?;
    confirm_go_start(&f, execution_id).await?;
    let first = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("first-steer-turn"),
            Some(json!({"content":[{"type":"text","text":"первый"}]})),
        )
        .await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let first: Value = first.json();
    let first_id: Uuid = first["input_id"].as_str().ok_or("first")?.parse()?;
    let first_command: Uuid = first["command_id"].as_str().ok_or("command")?.parse()?;
    let gate = canterlot_hub::delivery::dispatch::GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec![
            "pilot_v1".into(),
            "instructions_v1".into(),
            "go_execution_v1".into(),
            "send_now_v1".into(),
        ],
    };
    let dispatched = canterlot_hub::delivery::dispatch::dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate.clone(),
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(dispatched, canterlot_hub::delivery::dispatch::DispatchOutcome::Dispatched { execution_id: id, .. } if id == execution_id),
        "{dispatched:?}"
    );
    for receipt in [
        canterlot_hub::delivery::receipts::InputReceipt::Stored,
        canterlot_hub::delivery::receipts::InputReceipt::TransmissionStarted,
        canterlot_hub::delivery::receipts::InputReceipt::Accepted,
    ] {
        canterlot_hub::delivery::receipts::apply_input_receipt(
            &f.pool,
            first_command,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    let second = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("second-steer-turn"),
            Some(json!({"content":[{"type":"text","text":"второй"}]})),
        )
        .await;
    assert_eq!(
        second.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&second.body)
    );
    let second: Value = second.json();
    let second_id: Uuid = second["input_id"].as_str().ok_or("second")?.parse()?;
    let assignments_before: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    let send_now = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs/{second_id}/send-now"),
            Some("steer-key"),
            None,
        )
        .await;
    assert_eq!(
        send_now.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&send_now.body)
    );
    let send_now: Value = send_now.json();
    let steer_id: Uuid = send_now["requested"]["steer_command_id"]
        .as_str()
        .ok_or("steer id")?
        .parse()?;
    let (kind, account, model): (String, String, String) = sqlx::query_as(
        "select b.kind,b.account,b.model from commands c
           join go_command_bindings b on b.command_id=c.id where c.id=$1",
    )
    .bind(steer_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (kind.as_str(), account.as_str(), model.as_str()),
        ("go_steer", ACC_A, MODEL_PAID)
    );
    let replay = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs/{second_id}/send-now"),
            Some("steer-key"),
            None,
        )
        .await;
    assert_eq!(replay.status.as_u16(), 200);
    assert_eq!(replay.json::<Value>(), send_now);
    let again = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs/{second_id}/send-now"),
            Some("steer-other-key"),
            None,
        )
        .await;
    assert_eq!(again.status.as_u16(), 200);
    assert_eq!(
        again.json::<Value>(),
        json!({"already_requested":{"steer_command_id":steer_id}})
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        assignments, assignments_before,
        "steer must not add a turn assignment"
    );

    // Неподтверждённый ввод останавливает очередь; явный повтор новым ключом снимает паузу.
    let retry_chat = f
        .create(
            "retry-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    let retry_body: Value = retry_chat.json();
    let retry_conversation: Uuid = retry_body["conversation_id"]
        .as_str()
        .ok_or("retry id")?
        .parse()?;
    let retry_execution: Uuid = retry_body["execution"]["execution_id"]
        .as_str()
        .ok_or("retry exec")?
        .parse()?;
    confirm_go_start(&f, retry_execution).await?;
    let uncertain = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{retry_conversation}/inputs"),
            Some("uncertain-first"),
            Some(json!({"content":[{"type":"text","text":"мог уйти"}]})),
        )
        .await;
    assert_eq!(uncertain.status.as_u16(), 201);
    let uncertain: Value = uncertain.json();
    let uncertain_id: Uuid = uncertain["input_id"]
        .as_str()
        .ok_or("uncertain id")?
        .parse()?;
    let uncertain_command: Uuid = uncertain["command_id"]
        .as_str()
        .ok_or("uncertain cmd")?
        .parse()?;
    let dispatched = canterlot_hub::delivery::dispatch::dispatch_next_with_named_context(
        &f.pool,
        retry_conversation,
        gate.clone(),
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        dispatched,
        canterlot_hub::delivery::dispatch::DispatchOutcome::Dispatched { .. }
    ));
    for receipt in [
        canterlot_hub::delivery::receipts::InputReceipt::Stored,
        canterlot_hub::delivery::receipts::InputReceipt::TransmissionStarted,
        canterlot_hub::delivery::receipts::InputReceipt::AcceptanceUndetermined,
    ] {
        canterlot_hub::delivery::receipts::apply_input_receipt(
            &f.pool,
            uncertain_command,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    let pause: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(retry_conversation)
            .fetch_one(&f.pool)
            .await?;
    assert!(
        pause.to_string().contains("unconfirmed_delivery"),
        "{pause}"
    );
    let work_before: (i64, i64, String, i32) = sqlx::query_as(
        "select (select count(*) from commands where conversation_id=$1),
                (select count(*) from quota_turn_assignments where conversation_id=$1),
                (select state from inputs where id=$2),
                (select dispatch_attempt from commands where id=$3)",
    )
    .bind(retry_conversation)
    .bind(uncertain_id)
    .bind(uncertain_command)
    .fetch_one(&f.pool)
    .await?;
    let repeat_dispatch = canterlot_hub::delivery::dispatch::dispatch_next_with_named_context(
        &f.pool,
        retry_conversation,
        gate,
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        !matches!(
            repeat_dispatch,
            canterlot_hub::delivery::dispatch::DispatchOutcome::Dispatched { .. }
        ),
        "uncertain delivery must not be dispatched again: {repeat_dispatch:?}"
    );
    let work_after: (i64, i64, String, i32) = sqlx::query_as(
        "select (select count(*) from commands where conversation_id=$1),
                (select count(*) from quota_turn_assignments where conversation_id=$1),
                (select state from inputs where id=$2),
                (select dispatch_attempt from commands where id=$3)",
    )
    .bind(retry_conversation)
    .bind(uncertain_id)
    .bind(uncertain_command)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        work_after, work_before,
        "uncertain delivery must not add a command, assignment or attempt"
    );
    let retry = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{retry_conversation}/inputs"),
            Some("retry-new-key"),
            Some(json!({"content":[{"type":"text","text":"повтор осознанно"}],"retry_of":uncertain_id})),
        )
        .await;
    assert_eq!(
        retry.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&retry.body)
    );
    let pause: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(retry_conversation)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        pause,
        json!([]),
        "explicit retry must clear only its unconfirmed pause"
    );
    let (state, account): (String, String) = sqlx::query_as(
        "select i.state,b.account from inputs i join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
          where i.idempotency_key='uncertain-first'",
    )
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(
        (state.as_str(), account.as_str()),
        ("acceptance_unconfirmed", ACC_A)
    );
    let _ = first_id;
    Ok(())
}

#[tokio::test]
async fn owner_named_branch_and_side_copies_are_refused()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await?;
    let response = f
        .create(
            "copy-create",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"explicit","account":ACC_A}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let conversation: Uuid = response.json::<Value>()["conversation_id"]
        .as_str()
        .ok_or("id")?
        .parse()?;
    let side = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/side"),
            None,
            None,
        )
        .await;
    assert_eq!(
        side.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&side.body)
    );
    assert_eq!(
        side.json::<Value>()["error"]["details"]["reason"],
        "go_side_unsupported"
    );
    let branch = f
        .create(
            "branch-from-named",
            json!({
                "machine_id": f.machine,
                "harness": "opencode",
                "workdir": "/tmp/w",
                "model": MODEL_PAID,
                "effort": "medium",
                "permission_mode": "bypass",
                "start": true,
                "branch_from": {"conversation_id": conversation, "input_id": Uuid::now_v7(), "text": "ветка"}
            }),
        )
        .await;
    assert_eq!(
        branch.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&branch.body)
    );
    assert_eq!(
        branch.json::<Value>()["error"]["details"]["reason"],
        "go_branch_unsupported"
    );
    let branch_named = f
        .create(
            "branch-named-target",
            json!({
                "machine_id": f.machine,
                "harness": "opencode",
                "workdir": "/tmp/w",
                "model": MODEL_PAID,
                "effort": "medium",
                "permission_mode": "bypass",
                "start": true,
                "go_intent": {"kind":"explicit","account":ACC_A},
                "branch_from": {"conversation_id": conversation, "input_id": Uuid::now_v7(), "text": "ветка"}
            }),
        )
        .await;
    assert_eq!(
        branch_named.status.as_u16(),
        400,
        "{}",
        String::from_utf8_lossy(&branch_named.body)
    );
    assert_eq!(
        branch_named.json::<Value>()["error"]["details"]["field"],
        "go_intent"
    );
    let count: i64 = sqlx::query_scalar("select count(*) from conversations")
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(count, 1, "refused copies must not create chats");
    Ok(())
}
