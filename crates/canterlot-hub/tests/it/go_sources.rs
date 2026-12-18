//! Владельческие источники OpenCode Go: объявления машины через настоящий
//! управляющий поток, первый прямой опрос, обзор, права и K, явный перевод
//! старого входа, защита старых чатов и расписаний, поздний старый отчёт,
//! новая пара, конфликт источников, сбой переключения и совместимость.

use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    config::{HubTimers, LimitsConfig},
    go_declarations::{self, DeclarationOutcome},
    go_usage::{
        self, GoUsageSchedulerConfig, IgnoreReason, PollReplyTrust, PollSource, PollStart,
        PollStartRequest, RecordedPollReply,
    },
    grpc::PROTOCOL_VERSION,
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    machines::{self, NewMachine},
    quota_identity::QuotaPair,
    testkit::{self, TestClient, TestHub, TestHubOptions},
};
use canterlot_proto::{
    go_declarations::SCHEMA_VERSION,
    limits::MAX_MESSAGE_BYTES,
    worker::v1::{
        ControlDown, ControlUp, GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel,
        GoSourceDeclaration, GoSourceState, GoUsagePoll, GoUsagePollFailure,
        GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow,
        GoUsageWindowStatus, HarnessInfo, Hello, HelloReply, MachineReport, ModelInfo, StreamKind,
        control_down, control_up, hello_reply, worker_control_client::WorkerControlClient,
    },
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(15);
const PROFILE: Uuid = Uuid::from_u128(0x4710_0000_0000_7000_8000_0000_0000_0001);
const REVISION: Uuid = Uuid::from_u128(0x4710_0000_0000_7000_8000_0000_0000_0002);
const CONNECTION: Uuid = Uuid::from_u128(0x4710_0000_0000_7000_8000_0000_0000_0003);
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";

fn scheduler_config() -> GoUsageSchedulerConfig {
    GoUsageSchedulerConfig {
        tick: Duration::from_millis(20),
        periodic_target: Duration::from_secs(240),
        reply_timeout: Duration::from_secs(5),
        candidate_limit: 16,
        startup_invalidate: true,
        failure_jitter: Duration::ZERO,
    }
}

fn short_limits() -> LimitsConfig {
    let floor = Duration::from_millis(50);
    let mut limits = LimitsConfig {
        poll_min_interval: floor,
        ..LimitsConfig::default()
    };
    limits.poll_floor.insert("opencode".into(), floor);
    limits
}

async fn wait_until<F, Fut>(label: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    timeout(WAIT, async {
        loop {
            if condition().await {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("condition not reached: {label}"));
}

struct Worker {
    tx: mpsc::Sender<ControlUp>,
    stream: Streaming<ControlDown>,
}

impl Worker {
    async fn next(&mut self) -> control_down::Msg {
        timeout(WAIT, self.stream.message())
            .await
            .expect("hub message in time")
            .expect("stream transport")
            .expect("stream open")
            .msg
            .expect("control message")
    }

    async fn poll(&mut self) -> GoUsagePoll {
        loop {
            if let control_down::Msg::GoUsagePoll(poll) = self.next().await {
                return poll;
            }
        }
    }

    async fn send(&self, msg: control_up::Msg) {
        self.tx
            .send(ControlUp { msg: Some(msg) })
            .await
            .expect("control stream send");
    }
}

async fn connect(
    hub: &TestHub,
    machine: &NewMachine,
    capabilities: &[&str],
) -> (Worker, Vec<String>) {
    let (tx, rx) = mpsc::channel(32);
    let hello = Hello {
        installation_id: hub.installation.installation_id.to_string(),
        machine_id: machine.machine_id.to_string(),
        restore_generation: hub.installation.restore_generation.to_string(),
        protocol_version: PROTOCOL_VERSION,
        connection_id: Uuid::now_v7().to_string(),
        cj_journal_id: Uuid::now_v7().to_string(),
        boot_id: Uuid::now_v7().to_string(),
        stream_kind: StreamKind::Control as i32,
        optional_capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        ..Hello::default()
    };
    tx.send(ControlUp {
        msg: Some(control_up::Msg::Hello(hello)),
    })
    .await
    .expect("hello send");
    let endpoint = Endpoint::from_shared(format!("https://{}", hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect_timeout(WAIT)
        .connect()
        .await
        .unwrap();
    let mut client = WorkerControlClient::new(endpoint)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let mut request = Request::new(ReceiverStream::new(rx));
    let mut credential = format!("Bearer {}", machine.token)
        .parse::<tonic::metadata::MetadataValue<_>>()
        .unwrap();
    credential.set_sensitive(true);
    request.metadata_mut().insert("authorization", credential);
    let mut stream = client.control(request).await.unwrap().into_inner();
    let accepted = match timeout(WAIT, stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .msg
    {
        Some(control_down::Msg::HelloReply(HelloReply {
            result: Some(hello_reply::Result::Accepted(accepted)),
        })) => accepted,
        other => panic!("expected accepted hello, got {other:?}"),
    };
    (Worker { tx, stream }, accepted.capabilities)
}

fn model_details() -> Vec<GoLaunchModel> {
    vec![
        GoLaunchModel {
            model: MODEL.into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            default_effort: "medium".into(),
        },
        GoLaunchModel {
            model: "opencode-go/subq-savant-1.4-free".into(),
            efforts: vec!["medium".into(), "high".into()],
            default_effort: "medium".into(),
        },
    ]
}

fn declarations(account: &str) -> GoDeclarations {
    declarations_for(account, PROFILE, REVISION)
}

fn declarations_for(account: &str, profile: Uuid, revision: Uuid) -> GoDeclarations {
    let models = vec![
        MODEL.to_owned(),
        "opencode-go/subq-savant-1.4-free".to_owned(),
    ];
    GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: vec![GoSourceDeclaration {
            account: account.into(),
            profile_id: profile.to_string(),
            binding_revision: revision.to_string(),
            source_state: GoSourceState::Ready as i32,
        }],
        launches: vec![
            GoLaunchDeclaration {
                harness: "opencode".into(),
                account: account.into(),
                profile_id: profile.to_string(),
                binding_revision: revision.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: models.clone(),
                model_details: model_details(),
            },
            GoLaunchDeclaration {
                harness: "pi".into(),
                account: account.into(),
                profile_id: profile.to_string(),
                binding_revision: revision.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models,
                model_details: model_details(),
            },
        ],
    }
}

fn report(account: &str) -> MachineReport {
    let mut report = crate::support::task3::report();
    report.harnesses = vec![HarnessInfo {
        harness: "opencode".into(),
        provider: "opencode".into(),
        title: "OpenCode".into(),
        account: account.into(),
        permission_modes: vec!["bypass".into(), "ask".into(), "read_only".into()],
        settings_midsession: true,
        settings_midsession_effort: Some(true),
        models: vec![ModelInfo {
            id: MODEL.into(),
            title: MODEL.into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            ..Default::default()
        }],
        ..Default::default()
    }];
    report.go_declarations = Some(declarations(account));
    report
}

fn window(status: GoUsageWindowStatus, percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: status as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

fn success(poll: &GoUsagePoll, fetched_at: DateTime<Utc>) -> GoUsagePollResult {
    GoUsagePollResult {
        account: poll.account.clone(),
        profile_id: poll.profile_id.clone(),
        binding_revision: poll.binding_revision.clone(),
        attempt: poll.attempt,
        restore_generation: poll.restore_generation.clone(),
        connection_id: poll.connection_id.clone(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched_at.timestamp_millis()).unwrap(),
            rolling: Some(window(
                GoUsageWindowStatus::Ok,
                20,
                fetched_at + ChronoDuration::hours(4),
            )),
            weekly: Some(window(
                GoUsageWindowStatus::Ok,
                30,
                fetched_at + ChronoDuration::days(6),
            )),
            monthly: Some(window(
                GoUsageWindowStatus::Ok,
                40,
                fetched_at + ChronoDuration::days(20),
            )),
        }),
        failure: None,
    }
}

fn failure(poll: &GoUsagePoll, code: GoUsagePollFailureCode) -> GoUsagePollResult {
    GoUsagePollResult {
        account: poll.account.clone(),
        profile_id: poll.profile_id.clone(),
        binding_revision: poll.binding_revision.clone(),
        attempt: poll.attempt,
        restore_generation: poll.restore_generation.clone(),
        connection_id: poll.connection_id.clone(),
        success: None,
        failure: Some(GoUsagePollFailure {
            code: code as i32,
            retry_after_seconds: None,
        }),
    }
}

async fn db_now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn send(worker: &Worker, msg: control_up::Msg) {
    worker.send(msg).await;
}

fn status_of(response: &testkit::TestResponse) -> u16 {
    response.status.as_u16()
}

#[tokio::test]
async fn declaration_poll_inventory_policy_conversion_and_old_path_roundtrip() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                handshake: Duration::from_secs(5),
                dispatch_sweep: Duration::from_secs(60),
                ..HubTimers::default()
            },
            http: Some(testkit::test_http_config()),
            limits: short_limits(),
            go_usage_poll: Some(scheduler_config()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "go-worker").await?;
    let machine_id = machine.machine_id;
    let conversation = testkit::seed_conversation(&pool, owner, machine_id).await;
    sqlx::query(
        "update conversations set harness='opencode', model=$2, effort='medium',
                workdir='/tmp/w', permission_mode='bypass' where id=$1",
    )
    .bind(conversation)
    .bind(MODEL)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode','go-primary')
         on conflict do nothing",
    )
    .execute(&pool)
    .await?;
    let wake: DateTime<Utc> = db_now(&pool).await + ChronoDuration::hours(3);
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(conversation)
        .bind(json!([
            {"reason":"no_live_execution"},
            {"reason":"quota_exhausted","provider":"opencode","account":"go-primary",
             "window":"five_hour","wake_at":wake.to_rfc3339(),"unmetered":false}
        ]))
        .execute(&pool)
        .await?;
    let schedule = Uuid::now_v7();
    let target = json!({"kind":"existing_session","conversation_id":conversation});
    sqlx::query(
        "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,next_fire_at)
         values($1,$2,'legacy-go',true,'0 9 * * *','UTC',$3::jsonb,'prompt',now()+interval '1 day')",
    )
    .bind(schedule)
    .bind(owner)
    .bind(target.to_string())
    .execute(&pool)
    .await?;
    // Ожидающее одобрение отзывается вместе с правом делегатов.
    let approval = Uuid::now_v7();
    sqlx::query(
        "insert into go_explicit_approvals
           (approval_id,owner_id,operation_key,requested_by_conversation_id,
            machine_id,harness,account,profile_id,binding_revision,account_revision,
            catalog_generation,model,pricing,state,requested_at,updated_at)
         values($1,$2,'op-1',$3,$4,'opencode','go-primary',$5,$6,1,1,$7,'paid',
                'pending',now(),now())",
    )
    .bind(approval)
    .bind(owner)
    .bind(conversation)
    .bind(machine_id)
    .bind(PROFILE)
    .bind(REVISION)
    .bind(MODEL)
    .execute(&pool)
    .await?;

    let client = TestClient::in_process(canterlot_hub::http::router(
        hub.app()
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let (mut worker, capabilities) = connect(
        &hub,
        &machine,
        &[
            "pilot_v1",
            canterlot_hub::session::CAPABILITY_GO_DECLARATIONS_V1,
            canterlot_hub::session::CAPABILITY_GO_USAGE_POLL_V1,
        ],
    )
    .await;
    assert!(
        capabilities
            .iter()
            .any(|cap| cap == canterlot_hub::session::CAPABILITY_GO_USAGE_POLL_V1)
    );
    send(
        &worker,
        control_up::Msg::MachineReport(report("go-primary")),
    )
    .await;
    wait_until("declared poll source", || {
        let pool = pool.clone();
        async move {
            let source: Option<Uuid> = sqlx::query_scalar(
                "select source_machine_id from go_usage_poll_state where account='go-primary'",
            )
            .fetch_optional(&pool)
            .await
            .unwrap()
            .flatten();
            source == Some(machine_id)
        }
    })
    .await;
    let first_poll = worker.poll().await;
    assert_eq!(first_poll.account, "go-primary");
    assert_eq!(first_poll.profile_id, PROFILE.to_string());
    let fetched = db_now(&pool).await;
    worker
        .send(control_up::Msg::GoUsagePollResult(success(
            &first_poll,
            fetched,
        )))
        .await;
    wait_until("published first snapshot", || {
        let pool = pool.clone();
        async move {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from go_usage_snapshots where account='go-primary'",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            count >= 1
        }
    })
    .await;
    // Ручное обновление до перевода просит прямой опрос, а не прежнюю команду.
    let refreshed = client
        .send(Method::POST, "/api/v1/limits/refresh", None, None)
        .await;
    assert_eq!(
        status_of(&refreshed),
        202,
        "{:?}",
        refreshed.json::<Value>()
    );
    let legacy_polls: i64 = sqlx::query_scalar(
        "select count(*) from limit_polls where provider='opencode' and account='go-primary'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(legacy_polls, 0);
    let second_poll = worker.poll().await;
    assert!(second_poll.attempt > first_poll.attempt);
    assert_eq!(second_poll.account, "go-primary");
    let fetched = db_now(&pool).await;
    worker
        .send(control_up::Msg::GoUsagePollResult(success(
            &second_poll,
            fetched,
        )))
        .await;
    wait_until("published refreshed snapshot", || {
        let pool = pool.clone();
        async move {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from go_usage_snapshots where account='go-primary'",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            count >= 2
        }
    })
    .await;

    let inventory = client
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(status_of(&inventory), 200);
    let inventory_json: Value = inventory.json();
    let account = inventory_json["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "go-primary")
        .expect("declared account in inventory");
    assert_eq!(account["status"], "conflicted");
    assert_eq!(account["permissions"]["auto_enabled"], false);
    assert_eq!(account["permissions"]["delegates_allowed"], false);
    assert_eq!(account["permissions"]["revision"], 0);
    assert_eq!(inventory_json["turn_cost"]["turn_cost"], 5);
    assert_eq!(account["sources"][0]["machine_id"], machine_id.to_string());
    assert_eq!(account["consumers"].as_array().unwrap().len(), 2);
    let pi = account["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["harness"] == "pi")
        .expect("Pi consumer");
    assert!(pi["models"].as_array().unwrap().iter().any(|model| {
        model["model"] == MODEL
            && model["efforts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|effort| effort == "high")
    }));
    assert_eq!(account["poll"]["last_failure"], Value::Null);
    assert!(account["poll"]["started_at"].is_string());
    assert!(account["poll"]["age_seconds"].as_i64().unwrap() >= 0);
    assert_eq!(
        account["legacy_scopes"][0]["machine_id"],
        machine_id.to_string()
    );

    // Занятость, неоднозначность и незавершённые факты видны и блокируют подтверждение.
    let busy_execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state)
         values($1,$2,1,'running')",
    )
    .bind(busy_execution)
    .bind(conversation)
    .execute(&pool)
    .await?;
    let busy_command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}'::jsonb,'pending')",
    )
    .bind(busy_command)
    .bind(machine_id)
    .bind(conversation)
    .execute(&pool)
    .await?;
    let busy_input = Uuid::now_v7();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,
                            state,command_id,received_at)
         values($1,$2,$3,1,$4,'[]'::jsonb,'acceptance_unconfirmed',$5,now())",
    )
    .bind(busy_input)
    .bind(conversation)
    .bind(owner)
    .bind(busy_input.to_string())
    .bind(busy_command)
    .execute(&pool)
    .await?;
    let busy_run = Uuid::now_v7();
    sqlx::query(
        "insert into schedule_runs(id,schedule_id,owner_id,scheduled_at,claimed_revision,
                                   state,idempotency_key)
         values($1,$2,$3,now(),1,'claimed',$4)",
    )
    .bind(busy_run)
    .bind(schedule)
    .bind(owner)
    .bind(format!("busy-run-{busy_run}"))
    .execute(&pool)
    .await?;
    let busy_preview = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(json!({
                "kind": "conversion",
                "account": "go-primary",
                "polling_machine_id": machine_id,
                "legacy_scopes": [],
            })),
        )
        .await;
    assert_eq!(status_of(&busy_preview), 200);
    let busy_preview_json: Value = busy_preview.json();
    assert_ne!(busy_preview_json["status"], "ready", "{busy_preview_json}");
    assert!(
        busy_preview_json["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "turn_in_flight")
    );
    let busy_confirm = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some("confirm-busy"),
            Some(json!({
                "preview_id": busy_preview_json["preview_id"],
                "confirmation_id": busy_preview_json["confirmation_id"],
                "kind": "conversion",
                "account": "go-primary",
                "expected": busy_preview_json["expected"],
            })),
        )
        .await;
    assert_eq!(status_of(&busy_confirm), 409);
    assert_eq!(
        busy_confirm.json::<Value>()["error"]["code"],
        "go_accounts_conflict"
    );
    sqlx::query("delete from schedule_runs where id=$1")
        .bind(busy_run)
        .execute(&pool)
        .await?;
    sqlx::query("delete from inputs where id=$1")
        .bind(busy_input)
        .execute(&pool)
        .await?;
    sqlx::query("delete from commands where id=$1")
        .bind(busy_command)
        .execute(&pool)
        .await?;
    sqlx::query("delete from executions where id=$1")
        .bind(busy_execution)
        .execute(&pool)
        .await?;
    // Права с идемпотентностью и отзывом одобрений.
    let permissions_path = "/api/v1/go-accounts/go-primary/permissions";
    let body = json!({"auto_enabled": true, "delegates_allowed": true, "base_revision": 0});
    let first = client
        .send(
            Method::PUT,
            permissions_path,
            Some("perm-1"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status_of(&first), 200);
    assert_eq!(first.json::<Value>()["revision"], 1);
    let repeat = client
        .send(
            Method::PUT,
            permissions_path,
            Some("perm-1"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status_of(&repeat), 200);
    assert_eq!(repeat.json::<Value>(), first.json::<Value>());
    let conflict = client
        .send(
            Method::PUT,
            permissions_path,
            Some("perm-1"),
            Some(json!({"auto_enabled": false, "delegates_allowed": false, "base_revision": 0})),
        )
        .await;
    assert_eq!(status_of(&conflict), 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let revoked = client
        .send(
            Method::PUT,
            permissions_path,
            Some("perm-2"),
            Some(json!({"auto_enabled": false, "delegates_allowed": false, "base_revision": 1})),
        )
        .await;
    assert_eq!(status_of(&revoked), 200);
    assert_eq!(revoked.json::<Value>()["revision"], 2);
    let approval_state: String =
        sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
            .bind(approval)
            .fetch_one(&pool)
            .await?;
    assert_eq!(approval_state, "revoked");

    // K по умолчанию 5, целое 0..100, действующая ревизия и конфликт устаревания.
    let k_path = "/api/v1/go-selection-settings";
    let k = client
        .send(
            Method::PUT,
            k_path,
            Some("k-1"),
            Some(json!({"turn_cost": 7, "base_revision": 0})),
        )
        .await;
    assert_eq!(status_of(&k), 200);
    assert_eq!(k.json::<Value>()["turn_cost"], 7);
    assert_eq!(k.json::<Value>()["revision"], 1);
    let k_repeat = client
        .send(
            Method::PUT,
            k_path,
            Some("k-1"),
            Some(json!({"turn_cost": 7, "base_revision": 0})),
        )
        .await;
    assert_eq!(status_of(&k_repeat), 200);
    assert_eq!(k_repeat.json::<Value>(), k.json::<Value>());
    let invalid = client
        .send(
            Method::PUT,
            k_path,
            Some("k-bad"),
            Some(json!({"turn_cost": 101, "base_revision": 1})),
        )
        .await;
    assert_eq!(status_of(&invalid), 422);
    assert_eq!(
        invalid.json::<Value>()["error"]["code"],
        "go_accounts_invalid"
    );
    let stale_k = client
        .send(
            Method::PUT,
            k_path,
            Some("k-stale"),
            Some(json!({"turn_cost": 6, "base_revision": 0})),
        )
        .await;
    assert_eq!(status_of(&stale_k), 409);
    assert_eq!(
        stale_k.json::<Value>()["error"]["code"],
        "go_accounts_conflict"
    );
    let k2 = client
        .send(
            Method::PUT,
            k_path,
            Some("k-2"),
            Some(json!({"turn_cost": 6, "base_revision": 1})),
        )
        .await;
    assert_eq!(status_of(&k2), 200);
    assert_eq!(k2.json::<Value>()["revision"], 2);

    // Явный предпросмотр: затронутые чат и расписание, точные свидетельства и ревизии.
    let preview_path = "/api/v1/go-accounts/conversion/preview";
    let preview_body = json!({
        "kind": "conversion",
        "account": "go-primary",
        "polling_machine_id": machine_id,
        "legacy_scopes": [],
    });
    let preview = client
        .send(Method::POST, preview_path, None, Some(preview_body.clone()))
        .await;
    assert_eq!(status_of(&preview), 200, "{:?}", preview.json::<Value>());
    let preview_json: Value = preview.json();
    assert_eq!(preview_json["status"], "ready");
    assert_eq!(
        preview_json["affected"]["chats"][0]["conversation_id"],
        conversation.to_string()
    );
    assert_eq!(
        preview_json["affected"]["schedules"][0]["schedule_id"],
        schedule.to_string()
    );
    assert!(
        preview_json["expected"]["snapshot_attempt"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );
    assert_eq!(preview_json["expected"]["permission_revision"], 2);
    assert_eq!(preview_json["expected"]["turn_cost_revision"], 2);
    assert!(preview_json["legacy_scopes"].as_array().unwrap().len() == 1);
    let preview_id = preview_json["preview_id"].as_str().unwrap().to_owned();
    let confirmation_id = preview_json["confirmation_id"].as_str().unwrap().to_owned();
    let expected = preview_json["expected"].clone();
    // Устаревший предпросмотр после смены ревизии политики отклоняется без записи.
    let changed = client
        .send(
            Method::PUT,
            permissions_path,
            Some("perm-3"),
            Some(json!({"auto_enabled": true, "delegates_allowed": false, "base_revision": 2})),
        )
        .await;
    assert_eq!(status_of(&changed), 200);
    let confirm_path = "/api/v1/go-accounts/conversion/confirm";
    let confirm_body = json!({
        "preview_id": preview_id,
        "confirmation_id": confirmation_id,
        "kind": "conversion",
        "account": "go-primary",
        "expected": expected,
    });
    let stale_confirm = client
        .send(
            Method::POST,
            confirm_path,
            Some("confirm-stale"),
            Some(confirm_body.clone()),
        )
        .await;
    assert_eq!(status_of(&stale_confirm), 409);
    assert_eq!(
        stale_confirm.json::<Value>()["error"]["code"],
        "go_accounts_conflict"
    );
    let lifecycle_before: i64 =
        sqlx::query_scalar("select count(*) from quota_pair_lifecycle where account='go-primary'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(lifecycle_before, 0);
    assert!(preview_json["expected"].is_object());

    // Новый предпросмотр после смены и явное подтверждение.
    let preview2 = client
        .send(Method::POST, preview_path, None, Some(preview_body.clone()))
        .await;
    assert_eq!(status_of(&preview2), 200);
    let preview2_json: Value = preview2.json();
    assert_eq!(preview2_json["status"], "ready", "{preview2_json}");
    let confirm_body2 = json!({
        "preview_id": preview2_json["preview_id"],
        "confirmation_id": preview2_json["confirmation_id"],
        "kind": "conversion",
        "account": "go-primary",
        "expected": preview2_json["expected"],
    });
    let confirmed = client
        .send(
            Method::POST,
            confirm_path,
            Some("confirm-ok"),
            Some(confirm_body2.clone()),
        )
        .await;
    assert_eq!(
        status_of(&confirmed),
        200,
        "{:?}",
        confirmed.json::<Value>()
    );
    let view: Value = confirmed.json();
    let named = view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "go-primary")
        .unwrap();
    assert_eq!(named["lifecycle"]["mode"], "named");
    assert_eq!(named["lifecycle"]["origin"], "converted");
    assert_eq!(named["status"], "ready", "{named}");
    let projected_before: (Option<i32>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select five_hour_used_permille, five_hour_resets_at from provider_limits
          where provider='opencode' and account='go-primary'",
    )
    .fetch_one(&pool)
    .await?;
    let history_before: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-primary'",
    )
    .fetch_one(&pool)
    .await?;
    let schedule_enabled: bool = sqlx::query_scalar("select enabled from schedules where id=$1")
        .bind(schedule)
        .fetch_one(&pool)
        .await?;
    assert!(!schedule_enabled);
    let schedule_events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='schedule_changed'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(schedule_events, 1);
    let hold_after: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        hold_after
            .as_array()
            .unwrap()
            .iter()
            .any(|hold| { hold["reason"] == "quota_exhausted" && hold["account"] == "go-primary" })
    );
    let readable = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}"),
            None,
            None,
        )
        .await;
    assert_eq!(status_of(&readable), 200);
    // Повтор того же ключа возвращает сохранённый ответ без новой записи.
    let replay = client
        .send(
            Method::POST,
            confirm_path,
            Some("confirm-ok"),
            Some(confirm_body2),
        )
        .await;
    assert_eq!(status_of(&replay), 200);
    assert_eq!(replay.json::<Value>(), view);
    let schedule_events_after: i64 =
        sqlx::query_scalar("select count(*) from events where kind='schedule_changed'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(schedule_events_after, 1);

    // Прежний путь пары закрыт, а история и проекция сохраняются.
    let sources = client
        .send(Method::GET, "/api/v1/limit-sources", None, None)
        .await;
    assert_eq!(status_of(&sources), 200);
    let sources_json: Value = sources.json();
    assert!(
        sources_json["consumers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|consumer| {
                consumer["harness"] == "opencode"
                    && consumer["models"].as_array().unwrap().iter().any(|model| {
                        model["resolution"]["kind"] == "conflict"
                            && model["resolution"]["reason"]["code"] == "manual_target_unavailable"
                    })
            })
    );
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let late = limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: "opencode".into(),
            account: "go-primary".into(),
            window: Window::FiveHour,
            used_permille: 777,
            resets_at: Some(Utc::now() + ChronoDuration::hours(3)),
            observed_at: Utc::now(),
            source: ObservationSource::Poll,
            data_confidence: DataConfidence::Exact,
            machine_id,
            execution_id: None,
        },
        Utc::now(),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await?;
    assert!(late.stale);
    tx.commit().await?;
    let projected_after: (Option<i32>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select five_hour_used_permille, five_hour_resets_at from provider_limits
          where provider='opencode' and account='go-primary'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(projected_after, projected_before);
    let history_after: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-primary'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_after, history_before);

    // Ручное обновление после перевода объединяет прямой спрос и не шлёт прежний PollLimits.
    let refreshed_named = client
        .send(Method::POST, "/api/v1/limits/refresh", None, None)
        .await;
    assert_eq!(status_of(&refreshed_named), 202);
    let legacy_named: i64 = sqlx::query_scalar(
        "select count(*) from limit_polls where provider='opencode' and account='go-primary'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(legacy_named, 0);
    let pending: bool = sqlx::query_scalar(
        "select pending_refresh or outstanding_attempt is not null from go_usage_poll_state
          where owner_id=$1 and account='go-primary'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(pending);

    hub.shutdown.send(()).expect("hub shutdown");
    hub.join.await??;
    Ok(())
}

async fn apply_declarations(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
) -> TestResult {
    apply_declarations_for(pool, owner, machine, account, PROFILE, REVISION).await
}

async fn apply_declarations_for(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    profile: Uuid,
    revision: Uuid,
) -> TestResult {
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(pool)
        .await?;
    let mut tx = canterlot_hub::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        CONNECTION,
        restore,
        true,
        Some(&declarations_for(account, profile, revision)),
        db_now(pool).await,
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    Ok(())
}

async fn clear_declarations(pool: &PgPool, owner: Uuid, machine: Uuid) -> TestResult {
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(pool)
        .await?;
    let mut tx = canterlot_hub::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        Uuid::now_v7(),
        restore,
        true,
        None,
        db_now(pool).await,
    )
    .await?;
    assert!(matches!(
        outcome,
        DeclarationOutcome::Invalid | DeclarationOutcome::Cleared
    ));
    tx.commit().await?;
    Ok(())
}

async fn publish_snapshot(pool: &PgPool, owner: Uuid, machine: Uuid, account: &str) -> TestResult {
    publish_snapshot_for(pool, owner, machine, account, PROFILE, REVISION, CONNECTION).await
}

async fn publish_snapshot_for(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    profile: Uuid,
    revision: Uuid,
    connection_id: Uuid,
) -> TestResult {
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode',$1)
         on conflict do nothing",
    )
    .bind(account)
    .execute(pool)
    .await?;
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(pool)
        .await?;
    let now = db_now(pool).await;
    {
        let mut tx = canterlot_hub::db::begin(pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            account,
            PollSource {
                machine_id: machine,
                profile_id: profile,
                binding_revision: revision,
            },
            now,
        )
        .await?;
        tx.commit().await?;
    }
    let mut tx = canterlot_hub::db::begin(pool).await?;
    sqlx::query("update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2")
        .bind(owner)
        .bind(account)
        .execute(&mut *tx)
        .await?;
    go_usage::request_poll_in_tx(&mut tx, owner, account, now).await?;
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: owner,
            account: account.to_owned(),
            connection: go_usage::AuthenticatedConnection {
                machine_id: machine,
                connection_id,
            },
            restore_generation: restore,
            reply_deadline: now + ChronoDuration::seconds(60),
        },
        now,
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected started poll, got {other:?}"),
    };
    tx.commit().await?;
    let fetched = db_now(pool).await;
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).unwrap(),
            rolling: Some(window(
                GoUsageWindowStatus::Ok,
                20,
                fetched + ChronoDuration::hours(4),
            )),
            weekly: Some(window(
                GoUsageWindowStatus::Ok,
                30,
                fetched + ChronoDuration::days(6),
            )),
            monthly: Some(window(
                GoUsageWindowStatus::Ok,
                40,
                fetched + ChronoDuration::days(20),
            )),
        }),
        failure: None,
    };
    let mut tx = canterlot_hub::db::begin(pool).await?;
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: go_usage::AuthenticatedConnection {
                machine_id: machine,
                connection_id,
            },
            restore_generation: restore,
            hub_received_at: db_now(pool).await,
            next_due_at: fetched + ChronoDuration::minutes(4),
        },
        &reply,
    )
    .await?;
    assert!(matches!(outcome, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn fresh_pair_source_conflict_failure_rollback_and_legacy_owner_compatibility() -> TestResult
{
    let pool = testkit::db().await;
    let fixture = crate::support::task7::Fixture::new(pool.clone()).await;
    let owner = fixture.seed.owner_id;
    let machine = fixture.seed.machine_id;
    let other_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other')")
        .bind(other_machine)
        .bind(owner)
        .execute(&pool)
        .await?;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','OpenCode','owner') on conflict do nothing",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    apply_declarations(&pool, owner, machine, "go-fresh").await?;
    publish_snapshot(&pool, owner, machine, "go-fresh").await?;
    let client = TestClient::in_process(canterlot_hub::http::router(
        fixture
            .state
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let preview_path = "/api/v1/go-accounts/conversion/preview";
    let fresh_body = json!({
        "kind": "fresh",
        "account": "go-fresh",
        "polling_machine_id": machine,
        "legacy_scopes": [],
    });
    let preview = client
        .send(Method::POST, preview_path, None, Some(fresh_body.clone()))
        .await;
    assert_eq!(status_of(&preview), 200, "{:?}", preview.json::<Value>());
    let preview_json: Value = preview.json();
    assert_eq!(preview_json["status"], "ready", "{preview_json}");
    assert_eq!(
        preview_json["affected"]["chats"].as_array().unwrap().len(),
        0
    );

    // Второй источник того же аккаунта — видимый конфликт и запрет подтверждения.
    apply_declarations(&pool, owner, other_machine, "go-fresh").await?;
    let conflicted = client
        .send(Method::POST, preview_path, None, Some(fresh_body.clone()))
        .await;
    assert_eq!(status_of(&conflicted), 200);
    let conflicted_json: Value = conflicted.json();
    assert_eq!(conflicted_json["status"], "conflicted");
    assert!(
        conflicted_json["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "source_conflict")
    );
    let confirm_path = "/api/v1/go-accounts/conversion/confirm";
    let conflict_confirm = client
        .send(
            Method::POST,
            confirm_path,
            Some("fresh-conflict"),
            Some(json!({
                "preview_id": conflicted_json["preview_id"],
                "confirmation_id": conflicted_json["confirmation_id"],
                "kind": "fresh",
                "account": "go-fresh",
                "expected": conflicted_json["expected"],
            })),
        )
        .await;
    assert_eq!(status_of(&conflict_confirm), 409);
    assert_eq!(
        conflict_confirm.json::<Value>()["error"]["code"],
        "go_accounts_conflict"
    );
    clear_declarations(&pool, owner, other_machine).await?;
    let lifecycle: i64 =
        sqlx::query_scalar("select count(*) from quota_pair_lifecycle where account='go-fresh'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(lifecycle, 0);

    // Последующий сбой опроса делает старый предпросмотр устаревшим; подтверждение не пишет.
    let preview_ok = client
        .send(Method::POST, preview_path, None, Some(fresh_body.clone()))
        .await;
    assert_eq!(status_of(&preview_ok), 200);
    let preview_ok_json: Value = preview_ok.json();
    assert_eq!(preview_ok_json["status"], "ready", "{preview_ok_json}");
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(&pool)
        .await?;
    let now = db_now(&pool).await;
    {
        let mut tx = canterlot_hub::db::begin(&pool).await?;
        sqlx::query(
            "update go_usage_poll_state set next_due_at=null where owner_id=$1 and account='go-fresh'",
        )
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        go_usage::request_poll_in_tx(&mut tx, owner, "go-fresh", now).await?;
        let started = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: owner,
                account: "go-fresh".into(),
                connection: go_usage::AuthenticatedConnection {
                    machine_id: machine,
                    connection_id: CONNECTION,
                },
                restore_generation: restore,
                reply_deadline: now + ChronoDuration::seconds(60),
            },
            now,
        )
        .await?
        {
            PollStart::Started(started) => started,
            other => panic!("expected started poll, got {other:?}"),
        };
        tx.commit().await?;
        let reply = failure(
            &GoUsagePoll {
                account: started.request.account.clone(),
                profile_id: started.request.profile_id.to_string(),
                binding_revision: started.request.binding_revision.to_string(),
                attempt: started.request.attempt,
                restore_generation: started.request.restore_generation.to_string(),
                connection_id: started.request.connection_id.to_string(),
            },
            GoUsagePollFailureCode::Network,
        );
        let mut tx = canterlot_hub::db::begin(&pool).await?;
        let outcome = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: owner,
                connection: go_usage::AuthenticatedConnection {
                    machine_id: machine,
                    connection_id: CONNECTION,
                },
                restore_generation: restore,
                hub_received_at: db_now(&pool).await,
                next_due_at: now + ChronoDuration::minutes(5),
            },
            &reply,
        )
        .await?;
        assert!(matches!(outcome, RecordedPollReply::Failed { .. }));
        tx.commit().await?;
    }
    let stale = client
        .send(Method::POST, preview_path, None, Some(fresh_body.clone()))
        .await;
    assert_eq!(status_of(&stale), 200);
    let stale_json: Value = stale.json();
    assert_eq!(stale_json["status"], "stale", "{stale_json}");
    let stale_confirm = client
        .send(
            Method::POST,
            confirm_path,
            Some("fresh-stale"),
            Some(json!({
                "preview_id": preview_ok_json["preview_id"],
                "confirmation_id": preview_ok_json["confirmation_id"],
                "kind": "fresh",
                "account": "go-fresh",
                "expected": preview_ok_json["expected"],
            })),
        )
        .await;
    assert_eq!(status_of(&stale_confirm), 409);
    assert_eq!(
        stale_confirm.json::<Value>()["error"]["code"],
        "go_accounts_conflict"
    );

    // Новый успешный опрос возвращает готовность; явное подтверждение создаёт именованную пару B.
    publish_snapshot(&pool, owner, machine, "go-fresh").await?;
    let ready = client
        .send(Method::POST, preview_path, None, Some(fresh_body))
        .await;
    assert_eq!(status_of(&ready), 200);
    let ready_json: Value = ready.json();
    assert_eq!(ready_json["status"], "ready", "{ready_json}");
    let confirm = client
        .send(
            Method::POST,
            confirm_path,
            Some("fresh-ok"),
            Some(json!({
                "preview_id": ready_json["preview_id"],
                "confirmation_id": ready_json["confirmation_id"],
                "kind": "fresh",
                "account": "go-fresh",
                "expected": ready_json["expected"],
            })),
        )
        .await;
    assert_eq!(status_of(&confirm), 200, "{:?}", confirm.json::<Value>());
    let view: Value = confirm.json();
    let fresh = view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "go-fresh")
        .unwrap();
    assert_eq!(fresh["lifecycle"]["mode"], "named");
    assert_eq!(fresh["lifecycle"]["origin"], "fresh");
    // Старый owner остаётся в прежнем канале и принимает свои отчёты.
    let owner_lifecycle = view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "owner");
    assert!(owner_lifecycle.is_none_or(|row| row["lifecycle"]["mode"] == "legacy"));
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let legacy_report = limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: "opencode".into(),
            account: "owner".into(),
            window: Window::Weekly,
            used_permille: 120,
            resets_at: Some(Utc::now() + ChronoDuration::days(6)),
            observed_at: Utc::now(),
            source: ObservationSource::Poll,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        Utc::now(),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await?;
    assert!(!legacy_report.stale);
    tx.commit().await?;
    // Поздний отчёт старого канала для новой именованной пары отбрасывается.
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let old_fresh = limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: "opencode".into(),
            account: "go-fresh".into(),
            window: Window::Weekly,
            used_permille: 111,
            resets_at: Some(Utc::now() + ChronoDuration::days(6)),
            observed_at: Utc::now(),
            source: ObservationSource::Poll,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        Utc::now(),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await?;
    assert!(old_fresh.stale);
    tx.commit().await?;
    let _ = QuotaPair::new("opencode", "go-fresh")?;
    Ok(())
}

async fn observe(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    window: Window,
    used_permille: u16,
    observed_at: DateTime<Utc>,
) -> TestResult {
    let mut tx = canterlot_hub::db::begin(pool).await?;
    let _ = limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: "opencode".into(),
            account: account.into(),
            window,
            used_permille,
            resets_at: Some(observed_at + ChronoDuration::days(5)),
            observed_at,
            source: ObservationSource::Poll,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        observed_at + ChronoDuration::seconds(1),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn pair_events(pool: &PgPool, account: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from events
          where kind in ('limits_changed','limits_pair_invalidated')
            and payload->>'account'=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn trial_poll_is_isolated_until_exact_confirmation_and_stale_after_blocks() -> TestResult {
    let pool = testkit::db().await;
    let fixture = crate::support::task7::Fixture::new(pool.clone()).await;
    let client = TestClient::in_process(canterlot_hub::http::router(
        fixture
            .state
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let owner = fixture.seed.owner_id;
    let machine = fixture.seed.machine_id;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','OpenCode','go-a') on conflict (machine_id,harness)
         do update set provider=excluded.provider, account=excluded.account",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    let legacy_chat = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations set harness='opencode', model=$2, effort='medium',
                workdir='/tmp/w' where id=$1",
    )
    .bind(legacy_chat)
    .bind(MODEL)
    .execute(&pool)
    .await?;
    let legacy_at = db_now(&pool).await - ChronoDuration::minutes(5);
    observe(
        &pool,
        owner,
        machine,
        "go-a",
        Window::FiveHour,
        800,
        legacy_at,
    )
    .await?;
    observe(
        &pool,
        owner,
        machine,
        "go-a",
        Window::Weekly,
        700,
        legacy_at,
    )
    .await?;
    observe(
        &pool,
        owner,
        machine,
        "go-a",
        Window::Monthly,
        600,
        legacy_at,
    )
    .await?;
    let projection = || {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (Option<i32>, Option<i32>, Option<i32>)>(
                "select five_hour_used_permille, weekly_used_permille, monthly_used_permille
                   from provider_limits where provider='opencode' and account='go-a'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(projection().await, (Some(800), Some(700), Some(600)));
    let history_before: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    let events_before = pair_events(&pool, "go-a").await?;
    apply_declarations(&pool, owner, machine, "go-a").await?;
    publish_snapshot(&pool, owner, machine, "go-a").await?;
    // The trial reply is evidence only: live projection, history, events and holds stay legacy.
    assert_eq!(projection().await, (Some(800), Some(700), Some(600)));
    let history_trial: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_trial, history_before);
    assert_eq!(pair_events(&pool, "go-a").await?, events_before);
    let trial_alarms: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs where kind in ('limit_rule','limit_check')
          and payload->>'account'='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(trial_alarms, 0);
    let inventory = client
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    let inventory_json: Value = inventory.json();
    let account = inventory_json["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "go-a")
        .expect("trial account in inventory");
    assert_eq!(account["evidence"], "trial");
    assert_ne!(account["status"], "ready", "{account}");
    assert_eq!(account["windows"]["five_hour"]["used_permille"], 200);
    // Legacy polling continues while unconfirmed.
    let legacy_later = db_now(&pool).await;
    observe(
        &pool,
        owner,
        machine,
        "go-a",
        Window::FiveHour,
        810,
        legacy_later,
    )
    .await?;
    assert_eq!(projection().await.0, Some(810));
    let history_live: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_live, history_before + 1);
    // Configured stale_after (<300s) rejects a 10-second-old snapshot.
    let preview_body = json!({
        "kind": "conversion",
        "account": "go-a",
        "polling_machine_id": machine,
        "legacy_scopes": [],
    });
    let original_started: DateTime<Utc> = sqlx::query_scalar(
        "select hub_started_at from go_usage_snapshots where account='go-a' order by attempt desc limit 1",
    )
    .fetch_one(&pool)
    .await?;
    let preview = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(preview_body.clone()),
        )
        .await;
    assert_eq!(status_of(&preview), 200);
    let preview_json: Value = preview.json();
    assert_eq!(preview_json["status"], "ready", "{preview_json}");
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=hub_started_at - interval '10 seconds'
          where account='go-a'",
    )
    .execute(&pool)
    .await?;
    let short_limits = LimitsConfig {
        stale_after: Duration::from_secs(5),
        ..LimitsConfig::default()
    };
    let body = canterlot_hub::go_sources::GoConversionPreviewBody {
        kind: canterlot_hub::go_sources::GoConversionKind::Conversion,
        account: "go-a".into(),
        polling_machine_id: machine,
        legacy_scopes: Vec::new(),
    };
    let stale = canterlot_hub::go_sources::preview_conversion(
        &pool,
        owner,
        &body,
        Utc::now(),
        &short_limits,
    )
    .await?;
    assert_eq!(
        stale.status,
        canterlot_hub::go_sources::GoAccountStatus::Stale
    );
    assert!(stale.blockers.iter().any(|b| b.code == "snapshot_stale"));
    // Stale preview confirmation rolls back without publication or lifecycle.
    let confirm_path = "/api/v1/go-accounts/conversion/confirm";
    let stale_confirm = client
        .send(
            Method::POST,
            confirm_path,
            Some("trial-stale"),
            Some(json!({
                "preview_id": preview_json["preview_id"],
                "confirmation_id": preview_json["confirmation_id"],
                "kind": "conversion",
                "account": "go-a",
                "expected": preview_json["expected"],
            })),
        )
        .await;
    assert_eq!(status_of(&stale_confirm), 409);
    let lifecycle: i64 =
        sqlx::query_scalar("select count(*) from quota_pair_lifecycle where account='go-a'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(lifecycle, 0);
    assert_eq!(history_trial, history_before);
    assert_eq!(projection().await.0, Some(810));
    sqlx::query("update go_usage_snapshots set hub_started_at=$1 where account='go-a'")
        .bind(original_started)
        .execute(&pool)
        .await?;
    let ready = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(preview_body),
        )
        .await;
    let ready_json: Value = ready.json();
    assert_eq!(ready_json["status"], "ready", "{ready_json}");
    let history_before_confirm: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    let events_before_confirm = pair_events(&pool, "go-a").await?;
    let confirm = client
        .send(
            Method::POST,
            confirm_path,
            Some("trial-ok"),
            Some(json!({
                "preview_id": ready_json["preview_id"],
                "confirmation_id": ready_json["confirmation_id"],
                "kind": "conversion",
                "account": "go-a",
                "expected": ready_json["expected"],
            })),
        )
        .await;
    assert_eq!(status_of(&confirm), 200, "{:?}", confirm.json::<Value>());
    // Successful switch publishes current trial evidence once and keeps legacy history.
    assert_eq!(projection().await, (Some(200), Some(300), Some(400)));
    let history_after: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_after, history_before_confirm + 3);
    assert!(pair_events(&pool, "go-a").await? > events_before_confirm);
    let replay = client
        .send(
            Method::POST,
            confirm_path,
            Some("trial-ok"),
            Some(json!({
                "preview_id": ready_json["preview_id"],
                "confirmation_id": ready_json["confirmation_id"],
                "kind": "conversion",
                "account": "go-a",
                "expected": ready_json["expected"],
            })),
        )
        .await;
    assert_eq!(status_of(&replay), 200);
    let history_replay: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_replay, history_after);
    // Late legacy report after switch is dropped and does not touch projection/history.
    observe(
        &pool,
        owner,
        machine,
        "go-a",
        Window::FiveHour,
        999,
        db_now(&pool).await,
    )
    .await?;
    assert_eq!(projection().await, (Some(200), Some(300), Some(400)));
    let history_late: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='go-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_late, history_after);
    Ok(())
}

#[tokio::test]
async fn refresh_is_owner_provider_scoped_and_release_gate_closes_mutations() -> TestResult {
    use canterlot_hub::session::CAPABILITY_PILOT_V1;
    let pool = testkit::db().await;
    let fixture = crate::support::task7::Fixture::new(pool.clone()).await;
    let owner = fixture.seed.owner_id;
    let machine = fixture.seed.machine_id;
    // Disabled deployment refuses new owner mutations even with ready rows.
    let ungated =
        TestClient::in_process(canterlot_hub::http::router(fixture.state.clone())).as_owner();
    let denied = ungated
        .send(
            Method::PUT,
            "/api/v1/go-accounts/go-a/permissions",
            Some("release-perm"),
            Some(json!({"auto_enabled": true, "delegates_allowed": true, "base_revision": 0})),
        )
        .await;
    assert_eq!(status_of(&denied), 409);
    assert_eq!(
        denied.json::<Value>()["error"]["code"],
        "capability_missing"
    );
    let denied_k = ungated
        .send(
            Method::PUT,
            "/api/v1/go-selection-settings",
            Some("release-k"),
            Some(json!({"turn_cost": 5, "base_revision": 0})),
        )
        .await;
    assert_eq!(status_of(&denied_k), 409);
    let denied_confirm = ungated
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some("release-confirm"),
            Some(json!({
                "preview_id":"x",
                "confirmation_id":Uuid::now_v7(),
                "kind":"fresh",
                "account":"go-a",
                "expected":{
                    "polling_machine_id":machine,
                    "legacy_scopes":[],
                    "launches":[],
                    "permission_revision":0,
                    "turn_cost_revision":0
                }
            })),
        )
        .await;
    assert_eq!(status_of(&denied_confirm), 409);
    assert_eq!(
        denied_confirm.json::<Value>()["error"]["code"],
        "capability_missing"
    );
    let rows: i64 = sqlx::query_scalar(
        "select (select count(*) from go_account_permissions) + (select count(*) from go_selection_settings)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(rows, 0);
    // Prepare owner A machine with claude/owner and opencode/owner (trial declaration).
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
         values($1,'opencode','opencode','OpenCode','owner','[]') on conflict (machine_id,harness)
         do update set provider=excluded.provider, account=excluded.account",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    apply_declarations(&pool, owner, machine, "owner").await?;
    let mut lease_a = fixture.state.registry.connect_for_tests_with_credential(
        machine,
        &[CAPABILITY_PILOT_V1.to_owned()],
        vec![1],
    );
    // Another owner has its own codex/owner machine and must not be touched by owner A refresh.
    let other_owner = Uuid::now_v7();
    let other_machine = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(other_owner)
        .execute(&pool)
        .await?;
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other')")
        .bind(other_machine)
        .bind(other_owner)
        .execute(&pool)
        .await?;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'codex','codex','Codex','owner')",
    )
    .bind(other_machine)
    .execute(&pool)
    .await?;
    let source_only_profile = Uuid::now_v7();
    let source_only_rev = Uuid::now_v7();
    let foreign_profile = Uuid::now_v7();
    let foreign_rev = Uuid::now_v7();
    sqlx::query(
        "insert into go_account_revisions(machine_id,account,revision)
         values($1,'go-b',1),($2,'foreign',1)",
    )
    .bind(machine)
    .bind(other_machine)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         select $1,'go-b',$2,$3,'ready',1,$4,restore_generation from installation",
    )
    .bind(machine)
    .bind(source_only_profile)
    .bind(source_only_rev)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         select $1,'foreign',$2,$3,'ready',1,$4,restore_generation from installation",
    )
    .bind(other_machine)
    .bind(foreign_profile)
    .bind(foreign_rev)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await?;
    let mut lease_b = fixture.state.registry.connect_for_tests_with_credential(
        other_machine,
        &[CAPABILITY_PILOT_V1.to_owned()],
        vec![2],
    );
    let client = TestClient::in_process(canterlot_hub::http::router(
        fixture
            .state
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let refreshed = client
        .send(Method::POST, "/api/v1/limits/refresh", None, None)
        .await;
    assert_eq!(
        status_of(&refreshed),
        202,
        "{:?}",
        refreshed.json::<Value>()
    );
    let mut providers = Vec::new();
    while let Ok(message) = lease_a.commands().try_recv() {
        if let Some(canterlot_proto::worker::v1::control_down::Msg::PollLimits(poll)) = message.msg
        {
            providers.push(poll.provider);
        }
    }
    providers.sort();
    assert_eq!(providers, vec!["claude", "opencode"]);
    assert!(lease_b.commands().try_recv().is_err());
    let pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state where owner_id=$1 and account='owner'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(pending, "trial demand coexists with legacy refresh");
    let refreshed_json: Value = refreshed.json();
    assert!(
        refreshed_json["requested_accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["provider"] == "opencode" && row["account"] == "go-b")
    );
    let trial_pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state where owner_id=$1 and account='go-b'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(
        trial_pending,
        "source-only fresh B must request a trial poll"
    );
    let trial_legacy: i64 = sqlx::query_scalar(
        "select count(*) from limit_polls where provider='opencode' and account='go-b'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(trial_legacy, 0, "source-only B has no legacy PollLimits");
    let mut conn = pool.acquire().await?;
    let offered = limits::offerings(&mut conn, Some(owner), None).await?;
    assert!(
        !offered.iter().any(|row| row.account == "go-b"),
        "trial source-only B must not leak into global offerings"
    );
    drop(conn);
    let foreign_demand: i64 =
        sqlx::query_scalar("select count(*) from go_usage_poll_state where account='foreign'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        foreign_demand, 0,
        "foreign owner's trial must not be requested"
    );
    // Same-named provider codex/owner is not hijacked by opencode/owner declaration.
    let now = Utc::now();
    let sent = canterlot_hub::crunch::request_poll_outcome(
        &pool,
        &fixture.state.registry,
        "codex",
        "owner",
        Duration::from_secs(1),
        false,
        now,
    )
    .await?;
    assert_eq!(sent, canterlot_hub::crunch::PollRequest::Sent);
    let codex_poll = lease_b.commands().try_recv();
    assert!(
        matches!(
            codex_poll,
            Ok(canterlot_proto::worker::v1::ControlDown {
                msg: Some(canterlot_proto::worker::v1::control_down::Msg::PollLimits(
                    _
                ))
            })
        ),
        "codex/owner must still receive legacy polling"
    );
    // After named lifecycle, refresh sends direct demand without legacy PollLimits for opencode.
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id,updated_at)
         values($1,'opencode','owner','named','fresh',now(),$2,$3,now())",
    )
    .bind(owner)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(&pool)
    .await?;
    while lease_a.commands().try_recv().is_ok() {}
    let refreshed_named = client
        .send(Method::POST, "/api/v1/limits/refresh", None, None)
        .await;
    assert_eq!(status_of(&refreshed_named), 202);
    assert!(
        lease_a.commands().try_recv().is_err(),
        "named opencode must not receive legacy PollLimits after switch"
    );
    let legacy_open: i64 = sqlx::query_scalar(
        "select count(*) from limit_polls where provider='opencode' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        legacy_open, 1,
        "refresh after switch must not claim a new legacy poll"
    );
    Ok(())
}

#[tokio::test]
async fn machine_report_disappearance_conflict_and_midpoll_reply_trust() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                handshake: Duration::from_secs(5),
                dispatch_sweep: Duration::from_secs(60),
                ..HubTimers::default()
            },
            limits: short_limits(),
            go_usage_poll: Some(scheduler_config()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine1 = machines::add(&pool, owner, "worker-one").await?;
    let machine2 = machines::add(&pool, owner, "worker-two").await?;
    let caps = [
        "pilot_v1",
        canterlot_hub::session::CAPABILITY_GO_DECLARATIONS_V1,
        canterlot_hub::session::CAPABILITY_GO_USAGE_POLL_V1,
    ];
    let (mut worker1, _) = connect(&hub, &machine1, &caps).await;
    let (worker2, _) = connect(&hub, &machine2, &caps).await;
    let poll_state = || {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (Option<Uuid>, Option<i64>, Option<String>)>(
                "select source_machine_id, outstanding_attempt, last_failure_code
                   from go_usage_poll_state where account='go-rec'",
            )
            .fetch_optional(&pool)
            .await
            .unwrap()
            .unwrap_or((None, None, None))
        }
    };
    let snapshots = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from go_usage_snapshots where account='go-rec'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    send(&worker1, control_up::Msg::MachineReport(report("go-rec"))).await;
    wait_until("initial source", || {
        let pool = pool.clone();
        async move {
            let source: Option<Uuid> = sqlx::query_scalar(
                "select source_machine_id from go_usage_poll_state where account='go-rec'",
            )
            .fetch_optional(&pool)
            .await
            .unwrap()
            .flatten();
            source == Some(machine1.machine_id)
        }
    })
    .await;
    let first = worker1.poll().await;
    assert_eq!(first.attempt, 1);
    // Real machine report disappears while the poll is outstanding.
    let mut cleared = report("go-rec");
    cleared.go_declarations = Some(canterlot_proto::go_declarations::empty_declarations());
    send(&worker1, control_up::Msg::MachineReport(cleared)).await;
    wait_until("source cleared during poll", || async move {
        let (source, outstanding, _) = poll_state().await;
        source.is_none() && outstanding.is_none()
    })
    .await;
    let (source, outstanding, failure) = poll_state().await;
    assert_eq!(source, None);
    assert_eq!(outstanding, None);
    assert_eq!(failure.as_deref(), Some("source_changed"));
    let reply1 = success(&first, db_now(&pool).await);
    let connection = |machine: Uuid, poll: &GoUsagePoll| -> TestResult2 {
        Ok((
            go_usage::AuthenticatedConnection {
                machine_id: machine,
                connection_id: Uuid::parse_str(&poll.connection_id)?,
            },
            Uuid::parse_str(&poll.restore_generation)?,
        ))
    };
    let (conn1, restore1) = connection(machine1.machine_id, &first)?;
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let late = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: conn1,
            restore_generation: restore1,
            hub_received_at: db_now(&pool).await,
            next_due_at: db_now(&pool).await + ChronoDuration::minutes(5),
        },
        &reply1,
    )
    .await?;
    assert!(matches!(late, RecordedPollReply::Ignored(_)));
    tx.rollback().await?;
    assert_eq!(snapshots().await, 0);
    // Restore unique source; next poll works.
    send(&worker1, control_up::Msg::MachineReport(report("go-rec"))).await;
    wait_until("source restored", || async move {
        poll_state().await.0 == Some(machine1.machine_id)
    })
    .await;
    let second = worker1.poll().await;
    assert_eq!(second.attempt, 2);
    // Conflict mid-poll: second machine declares the same account.
    send(&worker2, control_up::Msg::MachineReport(report("go-rec"))).await;
    wait_until("conflict clears poll source", || async move {
        let (source, outstanding, _) = poll_state().await;
        source.is_none() && outstanding.is_none()
    })
    .await;
    let reply2 = success(&second, db_now(&pool).await);
    let (conn2, restore2) = connection(machine1.machine_id, &second)?;
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let late2 = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: conn2,
            restore_generation: restore2,
            hub_received_at: db_now(&pool).await,
            next_due_at: db_now(&pool).await + ChronoDuration::minutes(5),
        },
        &reply2,
    )
    .await?;
    assert!(matches!(late2, RecordedPollReply::Ignored(_)));
    tx.rollback().await?;
    assert_eq!(snapshots().await, 0);
    // Conflict disappears: remaining unique source is reconciled and polled.
    let mut no_decl = report("go-rec");
    no_decl.go_declarations = Some(canterlot_proto::go_declarations::empty_declarations());
    send(&worker2, control_up::Msg::MachineReport(no_decl)).await;
    wait_until("remaining unique source restored", || async move {
        poll_state().await.0 == Some(machine1.machine_id)
    })
    .await;
    let third = worker1.poll().await;
    assert_eq!(third.attempt, 3);
    // Reply-time conflict and restore mismatch are ignored before publication.
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         values($1,'go-rec',$2,$3,'ready',1,gen_random_uuid(),
                (select restore_generation from installation))",
    )
    .bind(machine2.machine_id)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await?;
    let reply3 = success(&third, db_now(&pool).await);
    let (conn3, restore3) = connection(machine1.machine_id, &third)?;
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let conflict_ignored = go_usage::record_reply_in_tx(
        &mut tx,
        trust_for(&pool, owner, conn3, restore3).await,
        &reply3,
    )
    .await?;
    assert!(matches!(
        conflict_ignored,
        RecordedPollReply::Ignored(IgnoreReason::WrongContext)
    ));
    tx.rollback().await?;
    sqlx::query("delete from go_profile_sources where machine_id=$1 and account='go-rec'")
        .bind(machine2.machine_id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "update go_profile_sources set restore_generation=$2
          where machine_id=$1 and account='go-rec'",
    )
    .bind(machine1.machine_id)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await?;
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let restore_ignored = go_usage::record_reply_in_tx(
        &mut tx,
        trust_for(&pool, owner, conn3, restore3).await,
        &reply3,
    )
    .await?;
    assert!(matches!(
        restore_ignored,
        RecordedPollReply::Ignored(IgnoreReason::WrongContext)
    ));
    tx.rollback().await?;
    sqlx::query(
        "update go_profile_sources set restore_generation=$2
          where machine_id=$1 and account='go-rec'",
    )
    .bind(machine1.machine_id)
    .bind(hub.installation.restore_generation)
    .execute(&pool)
    .await?;
    worker1
        .send(control_up::Msg::GoUsagePollResult(reply3.clone()))
        .await;
    wait_until("only current attempt published", || async move {
        snapshots().await == 1
    })
    .await;
    let attempt: i64 =
        sqlx::query_scalar("select attempt from go_usage_snapshots where account='go-rec'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(attempt, 3);
    let mut tx = canterlot_hub::db::begin(&pool).await?;
    let duplicate = go_usage::record_reply_in_tx(
        &mut tx,
        trust_for(&pool, owner, conn1, restore1).await,
        &reply1,
    )
    .await?;
    assert!(matches!(duplicate, RecordedPollReply::Ignored(_)));
    tx.rollback().await?;
    assert_eq!(snapshots().await, 1);
    hub.shutdown.send(()).expect("hub shutdown");
    hub.join.await??;
    Ok(())
}

async fn trust_for(
    pool: &PgPool,
    owner: Uuid,
    connection: go_usage::AuthenticatedConnection,
    restore_generation: Uuid,
) -> PollReplyTrust {
    let now = db_now(pool).await;
    PollReplyTrust {
        owner_id: owner,
        connection,
        restore_generation,
        hub_received_at: now,
        next_due_at: now + ChronoDuration::minutes(5),
    }
}

type TestResult2 =
    Result<(go_usage::AuthenticatedConnection, Uuid), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn conversion_isolates_named_b_and_active_work_and_keeps_old_reentry_closed() -> TestResult {
    let pool = testkit::db().await;
    let fixture = crate::support::task7::Fixture::new(pool.clone()).await;
    let client = TestClient::in_process(canterlot_hub::http::router(
        fixture
            .state
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let owner = fixture.seed.owner_id;
    let machine = fixture.seed.machine_id;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
         values($1,'opencode','opencode','OpenCode','owner',$2::jsonb)
         on conflict (machine_id,harness)
         do update set provider=excluded.provider, account=excluded.account,
                       models=excluded.models",
    )
    .bind(machine)
    .bind(json!([{"id": MODEL}]).to_string())
    .execute(&pool)
    .await?;
    let pb = Uuid::now_v7();
    let rb = Uuid::now_v7();
    apply_declarations_for(&pool, owner, machine, "go-b", pb, rb).await?;
    publish_snapshot_for(&pool, owner, machine, "go-b", pb, rb, CONNECTION).await?;
    let preview_b = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(json!({"kind":"fresh","account":"go-b","polling_machine_id":machine,"legacy_scopes":[]})),
        )
        .await;
    let preview_b_json: Value = preview_b.json();
    assert_eq!(preview_b_json["status"], "ready", "{preview_b_json}");
    let confirmed_b = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some("b-named"),
            Some(json!({
                "preview_id": preview_b_json["preview_id"],
                "confirmation_id": preview_b_json["confirmation_id"],
                "kind": "fresh",
                "account": "go-b",
                "expected": preview_b_json["expected"],
            })),
        )
        .await;
    assert_eq!(
        status_of(&confirmed_b),
        200,
        "{:?}",
        confirmed_b.json::<Value>()
    );
    // Named B chat on the same machine/harness and an active execution.
    let named_b = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations set harness='opencode', model=$2, workdir='/tmp/w' where id=$1",
    )
    .bind(named_b)
    .bind(MODEL)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_chat_bindings
           (conversation_id,owner_id,machine_id,harness,account,profile_id,
            current_binding_revision,last_account_revision,last_catalog_generation)
         values($1,$2,$3,'opencode','go-b',$4,$5,1,1)",
    )
    .bind(named_b)
    .bind(owner)
    .bind(machine)
    .bind(pb)
    .bind(rb)
    .execute(&pool)
    .await?;
    let b_execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(b_execution)
    .bind(named_b)
    .execute(&pool)
    .await?;
    let legacy_chat = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations set harness='opencode', model=$2, workdir='/tmp/w' where id=$1",
    )
    .bind(legacy_chat)
    .bind(MODEL)
    .execute(&pool)
    .await?;
    let pending_chat = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations set harness='opencode', model='opencode/other',
                pending_settings=$2::jsonb, workdir='/tmp/w' where id=$1",
    )
    .bind(pending_chat)
    .bind(json!({"model": MODEL}).to_string())
    .execute(&pool)
    .await?;
    let manual_chat = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations set harness='opencode', model='opencode/anthropic/claude',
                workdir='/tmp/w' where id=$1",
    )
    .bind(manual_chat)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into quota_binding_overrides
           (owner_id,machine_id,harness,group_kind,provider_group,target_kind,
            target_subscription,target_account,revision)
         values($1,$2,'opencode','prefix','opencode','pair','opencode','owner',1)",
    )
    .bind(owner)
    .bind(machine)
    .execute(&pool)
    .await?;
    let schedule_id = |_label: &str| Uuid::now_v7();
    let insert_schedule = |id: Uuid, label: &'static str, conversation: Uuid, enabled: bool| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,next_fire_at)
                 values($1,$2,$3,$4,'0 9 * * *','UTC',$5::jsonb,'p',now()+interval '1 day')",
            )
            .bind(id)
            .bind(owner)
            .bind(label)
            .bind(enabled)
            .bind(json!({"kind":"existing_session","conversation_id":conversation}).to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let b_schedule = schedule_id("b");
    insert_schedule(b_schedule, "b-schedule", named_b, true).await;
    let a_schedule = schedule_id("a");
    insert_schedule(a_schedule, "a-schedule", legacy_chat, true).await;
    // More than the old arbitrary page limit of schedules; all aimed at legacy A.
    sqlx::query(
        "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,next_fire_at)
         select gen_random_uuid(), $1, 'bulk-'||i, false, '0 9 * * *', 'UTC', $2::jsonb, 'p',
                now()+interval '1 day'
           from generate_series(1, 1001) i",
    )
    .bind(owner)
    .bind(json!({"kind":"existing_session","conversation_id":legacy_chat}).to_string())
    .execute(&pool)
    .await?;
    // Prior approvals for A and B must not be implicitly changed by converting A.
    let approval = |id: Uuid, key: &'static str, account: &'static str, conv: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "insert into go_explicit_approvals
                   (approval_id,owner_id,operation_key,requested_by_conversation_id,
                    machine_id,harness,account,profile_id,binding_revision,account_revision,
                    catalog_generation,model,pricing,state,requested_at,updated_at)
                 values($1,$2,$3,$4,$5,'opencode',$6,$7,$8,1,1,$9,'paid','pending',now(),now())",
            )
            .bind(id)
            .bind(owner)
            .bind(key)
            .bind(conv)
            .bind(machine)
            .bind(account)
            .bind(if account == "go-b" { pb } else { PROFILE })
            .bind(if account == "go-b" { rb } else { REVISION })
            .bind(MODEL)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let a_approval = Uuid::now_v7();
    let b_approval = Uuid::now_v7();
    approval(a_approval, "op-a", "owner", legacy_chat).await;
    approval(b_approval, "op-b", "go-b", named_b).await;
    sqlx::query(
        "insert into go_account_revisions(machine_id,account,revision)
         values($1,'owner',1) on conflict (machine_id,account) do update set revision=1",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         select $1,'owner',$2,$3,'ready',1,$4,restore_generation from installation",
    )
    .bind(machine)
    .bind(PROFILE)
    .bind(REVISION)
    .bind(CONNECTION)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_launch_declarations
           (machine_id,harness,account,profile_id,binding_revision,catalog_state,
            catalog_generation,connection_id,restore_generation)
         select $1,'opencode','owner',$2,$3,'ready',1,$4,restore_generation from installation",
    )
    .bind(machine)
    .bind(PROFILE)
    .bind(REVISION)
    .bind(CONNECTION)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_launch_models(machine_id,harness,account,model,efforts,default_effort)
         values($1,'opencode','owner',$2,array['medium','high'],'medium')",
    )
    .bind(machine)
    .bind(MODEL)
    .execute(&pool)
    .await?;
    publish_snapshot_for(
        &pool, owner, machine, "owner", PROFILE, REVISION, CONNECTION,
    )
    .await?;
    let preview_a = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(json!({"kind":"conversion","account":"owner","polling_machine_id":machine,"legacy_scopes":[]})),
        )
        .await;
    assert_eq!(
        status_of(&preview_a),
        200,
        "{:?}",
        preview_a.json::<Value>()
    );
    let preview_a_json: Value = preview_a.json();
    assert_eq!(
        preview_a_json["status"], "ready",
        "{}",
        preview_a_json["blockers"]
    );
    let chats: Vec<&str> = preview_a_json["affected"]["chats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["conversation_id"].as_str().unwrap())
        .collect();
    assert!(chats.contains(&legacy_chat.to_string().as_str()));
    assert!(chats.contains(&pending_chat.to_string().as_str()));
    assert!(chats.contains(&manual_chat.to_string().as_str()));
    assert!(
        !chats.contains(&named_b.to_string().as_str()),
        "named B must not be affected"
    );
    let schedules: Vec<&str> = preview_a_json["affected"]["schedules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["schedule_id"].as_str().unwrap())
        .collect();
    assert!(schedules.contains(&a_schedule.to_string().as_str()));
    assert!(!schedules.contains(&b_schedule.to_string().as_str()));
    assert!(
        schedules.len() >= 1002,
        "schedules beyond old limit must be listed"
    );
    let confirm_a = client
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some("a-confirm"),
            Some(json!({
                "preview_id": preview_a_json["preview_id"],
                "confirmation_id": preview_a_json["confirmation_id"],
                "kind": "conversion",
                "account": "owner",
                "expected": preview_a_json["expected"],
            })),
        )
        .await;
    assert_eq!(
        status_of(&confirm_a),
        200,
        "{:?}",
        confirm_a.json::<Value>()
    );
    let a_lifecycle: String = sqlx::query_scalar(
        "select mode from quota_pair_lifecycle where owner_id=$1 and account='owner'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(a_lifecycle, "named");
    let b_lifecycle: (String, String) = sqlx::query_as(
        "select mode, origin from quota_pair_lifecycle where owner_id=$1 and account='go-b'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(b_lifecycle, ("named".into(), "fresh".into()));
    let binding_account: String =
        sqlx::query_scalar("select account from go_chat_bindings where conversation_id=$1")
            .bind(named_b)
            .fetch_one(&pool)
            .await?;
    assert_eq!(binding_account, "go-b");
    let exec_state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(b_execution)
        .fetch_one(&pool)
        .await?;
    assert_eq!(exec_state, "running");
    let b_enabled: bool = sqlx::query_scalar("select enabled from schedules where id=$1")
        .bind(b_schedule)
        .fetch_one(&pool)
        .await?;
    let a_enabled: bool = sqlx::query_scalar("select enabled from schedules where id=$1")
        .bind(a_schedule)
        .fetch_one(&pool)
        .await?;
    assert!(b_enabled);
    assert!(!a_enabled);
    for approval_id in [a_approval, b_approval] {
        let state: String =
            sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
                .bind(approval_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(state, "pending");
    }
    // Old manual binding to the now named pair is blocked; non-Go auto stays outside.
    let snapshot = canterlot_hub::quota_snapshot::snapshot(&pool, owner).await?;
    let manual = canterlot_hub::limits_exemption::resolve_command_from_snapshot(
        &snapshot,
        owner,
        machine,
        "opencode",
        "opencode/anthropic/claude",
        false,
    );
    assert!(manual.conflict());
    let non_go = canterlot_hub::limits_exemption::resolve_command_from_snapshot(
        &snapshot,
        owner,
        machine,
        "opencode",
        "anthropic/claude",
        false,
    );
    assert!(non_go.exempt());
    let readable = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{legacy_chat}"),
            None,
            None,
        )
        .await;
    assert_eq!(status_of(&readable), 200);
    Ok(())
}

#[tokio::test]
async fn refresh_gate_off_keeps_legacy_and_creates_no_trial_demand() -> TestResult {
    use canterlot_hub::session::CAPABILITY_PILOT_V1;
    let pool = testkit::db().await;
    let fixture = crate::support::task7::Fixture::new(pool.clone()).await;
    let owner = fixture.seed.owner_id;
    let machine = fixture.seed.machine_id;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
         values($1,'opencode','opencode','OpenCode','owner','[]') on conflict (machine_id,harness)
         do update set provider=excluded.provider, account=excluded.account",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    apply_declarations(&pool, owner, machine, "owner").await?;
    let named_profile = Uuid::now_v7();
    let named_rev = Uuid::now_v7();
    let trial_profile = Uuid::now_v7();
    let trial_rev = Uuid::now_v7();
    sqlx::query(
        "insert into go_account_revisions(machine_id,account,revision)
         values($1,'go-b',1),($1,'go-trial',1)",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    for (account, profile, revision) in [
        ("go-b", named_profile, named_rev),
        ("go-trial", trial_profile, trial_rev),
    ] {
        sqlx::query(
            "insert into go_profile_sources
               (machine_id,account,profile_id,binding_revision,source_state,account_revision,
                connection_id,restore_generation)
             select $1,$2,$3,$4,'ready',1,$5,restore_generation from installation",
        )
        .bind(machine)
        .bind(account)
        .bind(profile)
        .bind(revision)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await?;
    }
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
            polling_machine_id,updated_at)
         values($1,'opencode','go-b','named','fresh',now(),$2,$3,now())",
    )
    .bind(owner)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(&pool)
    .await?;
    let mut lease = fixture.state.registry.connect_for_tests_with_credential(
        machine,
        &[CAPABILITY_PILOT_V1.to_owned()],
        vec![1],
    );
    for (name, state) in [
        ("release", fixture.state.clone()),
        (
            "declarations",
            fixture.state.clone().with_go_declarations_for_tests(),
        ),
        ("poll", fixture.state.clone().with_go_usage_poll_for_tests()),
    ] {
        sqlx::query("delete from limit_polls")
            .execute(&pool)
            .await?;
        while lease.commands().try_recv().is_ok() {}
        let client = TestClient::in_process(canterlot_hub::http::router(state)).as_owner();
        let refreshed = client
            .send(Method::POST, "/api/v1/limits/refresh", None, None)
            .await;
        assert_eq!(
            status_of(&refreshed),
            202,
            "{name}: {:?}",
            refreshed.json::<Value>()
        );
        let body: Value = refreshed.json();
        assert!(
            !body["requested_accounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["account"] == "go-b" || row["account"] == "go-trial"),
            "{name}: partial gate must not demand trial/named pairs"
        );
        let mut providers = Vec::new();
        while let Ok(message) = lease.commands().try_recv() {
            if let Some(canterlot_proto::worker::v1::control_down::Msg::PollLimits(poll)) =
                message.msg
            {
                providers.push((poll.provider, poll.account));
            }
        }
        providers.sort();
        assert_eq!(
            providers,
            vec![
                ("claude".to_owned(), "owner".to_owned()),
                ("opencode".to_owned(), "owner".to_owned())
            ],
            "{name}: legacy refresh stays intact"
        );
        let direct: i64 = sqlx::query_scalar(
            "select count(*) from go_usage_poll_state
              where owner_id=$1 and account in ('owner','go-b','go-trial')",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            direct, 0,
            "{name}: gate-off HTTP refresh must not create trial demand"
        );
    }
    sqlx::query("delete from limit_polls")
        .execute(&pool)
        .await?;
    while lease.commands().try_recv().is_ok() {}
    let joint = TestClient::in_process(canterlot_hub::http::router(
        fixture
            .state
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let refreshed = joint
        .send(Method::POST, "/api/v1/limits/refresh", None, None)
        .await;
    assert_eq!(
        status_of(&refreshed),
        202,
        "{:?}",
        refreshed.json::<Value>()
    );
    let body: Value = refreshed.json();
    for account in ["go-b", "go-trial"] {
        assert!(
            body["requested_accounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["provider"] == "opencode" && row["account"] == account),
            "joint seam must request trial/named pair {account}"
        );
    }
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from go_usage_poll_state
          where owner_id=$1 and account in ('owner','go-b','go-trial') and pending_refresh",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        pending, 3,
        "joint seam must create direct demand for owner, named B and trial"
    );
    Ok(())
}

#[tokio::test]
async fn partial_release_gates_keep_confirmation_closed_with_ready_preview() -> TestResult {
    let pool = testkit::db().await;
    let fixture = crate::support::task7::Fixture::new(pool.clone()).await;
    let owner = fixture.seed.owner_id;
    let machine = fixture.seed.machine_id;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','OpenCode','legacy-a')
         on conflict (machine_id,harness)
         do update set provider=excluded.provider, account=excluded.account",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    apply_declarations(&pool, owner, machine, "legacy-a").await?;
    publish_snapshot(&pool, owner, machine, "legacy-a").await?;
    let preview_path = "/api/v1/go-accounts/conversion/preview";
    let confirm_path = "/api/v1/go-accounts/conversion/confirm";
    let preview_body = json!({
        "kind": "conversion",
        "account": "legacy-a",
        "polling_machine_id": machine,
        "legacy_scopes": [],
    });
    let reader =
        TestClient::in_process(canterlot_hub::http::router(fixture.state.clone())).as_owner();
    let preview = reader
        .send(Method::POST, preview_path, None, Some(preview_body))
        .await;
    assert_eq!(status_of(&preview), 200, "{:?}", preview.json::<Value>());
    let preview_json: Value = preview.json();
    assert_eq!(preview_json["status"], "ready", "{preview_json}");
    let confirm_body = json!({
        "preview_id": preview_json["preview_id"],
        "confirmation_id": preview_json["confirmation_id"],
        "kind": "conversion",
        "account": "legacy-a",
        "expected": preview_json["expected"],
    });
    for (name, state) in [
        ("release", fixture.state.clone()),
        (
            "declarations",
            fixture.state.clone().with_go_declarations_for_tests(),
        ),
        ("poll", fixture.state.clone().with_go_usage_poll_for_tests()),
    ] {
        let client = TestClient::in_process(canterlot_hub::http::router(state)).as_owner();
        let denied = client
            .send(
                Method::POST,
                confirm_path,
                Some(&format!("confirm-{name}")),
                Some(confirm_body.clone()),
            )
            .await;
        assert_eq!(
            status_of(&denied),
            409,
            "{name}: {:?}",
            denied.json::<Value>()
        );
        assert_eq!(
            denied.json::<Value>()["error"]["code"],
            "capability_missing",
            "{name}"
        );
        let lifecycle: i64 = sqlx::query_scalar(
            "select count(*) from quota_pair_lifecycle where owner_id=$1 and account='legacy-a'",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await?;
        assert_eq!(lifecycle, 0, "{name}: partial gates must not switch pair");
    }
    let joint = TestClient::in_process(canterlot_hub::http::router(
        fixture
            .state
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let confirmed = joint
        .send(
            Method::POST,
            confirm_path,
            Some("confirm-joint"),
            Some(confirm_body),
        )
        .await;
    assert_eq!(
        status_of(&confirmed),
        200,
        "{:?}",
        confirmed.json::<Value>()
    );
    let lifecycle: (String, String, Option<Uuid>) = sqlx::query_as(
        "select mode, origin, polling_machine_id from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account='legacy-a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        lifecycle,
        ("named".to_owned(), "converted".to_owned(), Some(machine))
    );
    let projection: (Option<i32>, Option<i32>, Option<i32>) = sqlx::query_as(
        "select five_hour_used_permille, weekly_used_permille, monthly_used_permille
           from provider_limits where provider='opencode' and account='legacy-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(projection, (Some(200), Some(300), Some(400)));
    let invalidations: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='limits_pair_invalidated' and payload->>'account'='legacy-a'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(
        invalidations >= 1,
        "joint confirmation must emit invalidation"
    );
    Ok(())
}
