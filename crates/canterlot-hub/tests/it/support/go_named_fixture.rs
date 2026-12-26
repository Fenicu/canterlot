//! Синтетическая установка именованного OpenCode Go для интеграционных
//! сценариев журнала и ручного вливания. Внешних провайдеров и секретов нет.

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

pub const ACC_A: &str = "go-primary";
pub const ACC_B: &str = "go-second";
pub const MODEL_PAID: &str = "opencode-go/test-paid";
pub const MODEL_FREE: &str = "opencode-go/test-free";
pub const PROFILE_A: Uuid = Uuid::from_u128(0x4830_0000_0000_7000_8000_0000_0000_0001);
pub const REV_A: Uuid = Uuid::from_u128(0x4830_0000_0000_7000_8000_0000_0000_0011);

pub fn at(seconds: i64) -> DateTime<Utc> {
    Utc::now() - ChronoDuration::seconds(60) + ChronoDuration::seconds(seconds)
}

fn profile_for(account: &str) -> Uuid {
    match account {
        ACC_A => PROFILE_A,
        other => panic!("unknown synthetic account {other}"),
    }
}

fn revision_for(account: &str) -> Uuid {
    match account {
        ACC_A => REV_A,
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

pub fn create_body(
    machine: Uuid,
    harness: &str,
    model: &str,
    effort: &str,
    intent: Value,
) -> Value {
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

pub struct Fixture {
    pub pool: PgPool,
    pub owner: Uuid,
    pub machine: Uuid,
    pub connection: Uuid,
    pub restore: Uuid,
    pub credential: Vec<u8>,
    pub client: TestClient,
    pub _session: testkit::FakeSession,
    pub _dir: TempDir,
}

impl Fixture {
    pub async fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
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
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'go-review-test')")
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
            "update machines set capabilities=array['pilot_v1','instructions_v1','session_tools_v1','go_execution_v1','send_now_v1'],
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
        let mut whitelist = Vec::new();
        for model in [MODEL_PAID, MODEL_FREE] {
            whitelist.push(json!({"harness": "opencode", "model": model}));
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
                    candidates: vec![candidate("opencode", MODEL_PAID, None)],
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
        let declarations = GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![GoSourceDeclaration {
                account: ACC_A.to_owned(),
                profile_id: profile_for(ACC_A).to_string(),
                binding_revision: revision_for(ACC_A).to_string(),
                source_state: GoSourceState::Ready as i32,
            }],
            launches: vec![GoLaunchDeclaration {
                harness: "opencode".to_owned(),
                account: ACC_A.to_owned(),
                profile_id: profile_for(ACC_A).to_string(),
                binding_revision: revision_for(ACC_A).to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.to_owned(), MODEL_FREE.to_owned()],
                model_details: vec![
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
                ],
            }],
        };
        let mut tx = canterlot_hub::db::begin(&pool).await?;
        let outcome = go_declarations::apply_report_declarations_in_tx(
            &mut tx,
            owner,
            machine,
            connection,
            restore,
            true,
            Some(&declarations),
            at(0),
        )
        .await?;
        assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
        tx.commit().await?;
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
        .bind(ACC_A)
        .bind(at(0))
        .bind(Uuid::now_v7())
        .bind(machine)
        .execute(&pool)
        .await?;
        publish_snapshot(&pool, owner, machine, connection, restore, None).await?;
        let client = TestClient::in_process(http::router(state.clone())).as_owner();
        Ok(Self {
            pool,
            owner,
            machine,
            connection,
            restore,
            credential,
            client,
            _session: session,
            _dir: dir,
        })
    }

    pub fn named_context(&self) -> canterlot_hub::go_named::NamedValidationContext {
        canterlot_hub::go_named::NamedValidationContext::with_authority(
            self.connection,
            self.restore,
            Duration::from_secs(300),
            Arc::new(PolicyNamedAuthority::new(price_book())),
        )
    }

    pub async fn create_named_chat(
        &self,
        key: &str,
    ) -> Result<(Uuid, Uuid), Box<dyn std::error::Error + Send + Sync>> {
        let response = self
            .client
            .send(
                Method::POST,
                "/api/v1/conversations",
                Some(key),
                Some(create_body(
                    self.machine,
                    "opencode",
                    MODEL_PAID,
                    "medium",
                    json!({"kind": "explicit", "account": ACC_A}),
                )),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            201,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        let body: Value = response.json();
        let conversation: Uuid = body["conversation_id"]
            .as_str()
            .ok_or("conversation id")?
            .parse()?;
        let execution: Uuid = body["execution"]["execution_id"]
            .as_str()
            .ok_or("execution id")?
            .parse()?;
        Ok((conversation, execution))
    }

    pub async fn confirm_start(
        &self,
        execution_id: Uuid,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
            .bind(execution_id)
            .fetch_one(&self.pool)
            .await?;
        self.ingest_sj(
            Uuid::now_v7(),
            0,
            vec![
                record_body::Body::ExecutionState(execution_state(
                    execution_id,
                    generation,
                    "starting",
                    "",
                )),
                record_body::Body::ExecutionState(execution_state(
                    execution_id,
                    generation,
                    "running",
                    "",
                )),
            ],
        )
        .await?;
        Ok(())
    }

    pub async fn submit_owner_input(
        &self,
        conversation: Uuid,
        key: &str,
        text: &str,
    ) -> Result<(Uuid, Uuid), Box<dyn std::error::Error + Send + Sync>> {
        let response = self
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{conversation}/inputs"),
                Some(key),
                Some(json!({"content":[{"type":"text","text":text}]})),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            201,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        let body: Value = response.json();
        let input: Uuid = body["input_id"].as_str().ok_or("input id")?.parse()?;
        let command: Uuid = body["command_id"].as_str().ok_or("command id")?.parse()?;
        Ok((input, command))
    }

    pub async fn ingest_sj(
        &self,
        journal_id: Uuid,
        start_seq: u64,
        bodies: Vec<record_body::Body>,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let count = bodies.len() as u64;
        let records = bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| JournalRecord {
                seq: start_seq + index as u64 + 1,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect();
        let batch = JournalRecords {
            journal_id: journal_id.to_string(),
            records,
        };
        let outcome = Ingest::new(self.pool.clone())
            .apply_batch(self.machine, &self.credential, JournalKind::Sj, &batch)
            .await?;
        assert_eq!(
            outcome,
            IngestOutcome::Committed {
                up_to_seq: start_seq + count
            }
        );
        Ok(start_seq + count)
    }

    pub async fn publish_snapshot(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        publish_snapshot(
            &self.pool,
            self.owner,
            self.machine,
            self.connection,
            self.restore,
            None,
        )
        .await
    }

    pub async fn publish_snapshot_started_at(
        &self,
        started_at: DateTime<Utc>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        publish_snapshot(
            &self.pool,
            self.owner,
            self.machine,
            self.connection,
            self.restore,
            Some(started_at),
        )
        .await
    }
}

pub fn execution_state(
    execution_id: Uuid,
    generation: i64,
    state: &str,
    outcome: &str,
) -> canterlot_proto::worker::v1::ExecutionState {
    canterlot_proto::worker::v1::ExecutionState {
        native_conversation_id: String::new(),
        execution_id: execution_id.to_string(),
        generation: generation as u64,
        state: state.into(),
        outcome: outcome.into(),
        fresh_fork: false,
        canonical_workdir: String::new(),
        canonical_source: String::new(),
        interrupted_git: None,
    }
}

async fn publish_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    started_at: Option<DateTime<Utc>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let account = ACC_A;
    // Триггер активации использует часы БД. Обычный опрос должен начинаться
    // после активации и после завершений, вошедших в границу попытки.
    let start = match started_at {
        Some(start) => start,
        None => {
            sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(pool)
                .await?
        }
    };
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
            start,
        )
        .await?;
        // Сценарий вызывает опрос напрямую, без ожидания планировщика.
        sqlx::query(
            "update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2",
        )
        .bind(owner)
        .bind(account)
        .execute(&mut *tx)
        .await?;
        go_usage::request_poll_in_tx(&mut tx, owner, account, start).await?;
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
                reply_deadline: start + ChronoDuration::minutes(1),
            },
            start,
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
    let received_at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await?;
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(received_at.timestamp_millis()).expect("positive ms"),
            rolling: Some(window(20, received_at + ChronoDuration::minutes(2))),
            weekly: Some(window(20, received_at + ChronoDuration::minutes(2))),
            monthly: Some(window(20, received_at + ChronoDuration::minutes(2))),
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
            next_due_at: received_at + ChronoDuration::minutes(5),
        },
        &reply,
    )
    .await?;
    assert!(matches!(recorded, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}
