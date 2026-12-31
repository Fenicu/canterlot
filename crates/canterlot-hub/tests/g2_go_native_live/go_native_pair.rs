//! Явное подтверждение нативной пары Go через настройки и карточку владельца.
//! Только синтетические данные; настоящие подписки и процессы не затрагиваются.

use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    activity::Thresholds,
    config::{ActivityConfig, LimitsConfig, MemoryConfig, SchedulerConfig, SessionToolsConfig},
    executions,
    http::router,
    scheduler::{ClaimedJob, JobKind},
    session_tools::{self, Caller, ToolContext, ToolErrorCode, settle::SettleConfig},
    singleton::Singleton,
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::worker_data_client::WorkerDataClient;
use chrono::TimeDelta;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tonic::{
    Request,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

use super::*;

fn long_scheduler() -> SchedulerConfig {
    SchedulerConfig {
        idle_poll: Duration::from_secs(3600),
        ..Default::default()
    }
}

async fn active_fixture(
    pool: PgPool,
) -> (Fixture, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
    let (f, data_tx, data_down) =
        Fixture::with_start_data_scheduler(pool, catalog(), long_scheduler()).await;
    activate(&f).await;
    reading_now(&f).await;
    (f, data_tx, data_down)
}

async fn active_fixture_with_session_tools(
    pool: PgPool,
) -> (Fixture, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
    let (f, data_tx, data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    activate(&f).await;
    reading_now(&f).await;
    (f, data_tx, data_down)
}

async fn acquire_manual_scheduler(pool: &PgPool) -> Singleton {
    Singleton::acquire(&pool.connect_options(), "scheduler")
        .await
        .expect("scheduler singleton acquire")
        .expect("scheduler singleton must be free before spawning the test hub")
}

async fn isolated_active_fixture(
    pool: PgPool,
) -> (
    Fixture,
    mpsc::Sender<pb::DataUp>,
    Streaming<pb::DataDown>,
    Singleton,
) {
    let scheduler = acquire_manual_scheduler(&pool).await;
    let (f, data_tx, data_down) =
        Fixture::with_start_data_scheduler(pool, catalog(), long_scheduler()).await;
    activate(&f).await;
    reading_now(&f).await;
    (f, data_tx, data_down, scheduler)
}

async fn isolated_active_fixture_with_session_tools(
    pool: PgPool,
) -> (
    Fixture,
    mpsc::Sender<pb::DataUp>,
    Streaming<pb::DataDown>,
    Singleton,
) {
    let scheduler = acquire_manual_scheduler(&pool).await;
    let (f, data_tx, data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    activate(&f).await;
    reading_now(&f).await;
    (f, data_tx, data_down, scheduler)
}

async fn reader(f: &Fixture, owner: Uuid, mode: &str, parent: Option<Uuid>) -> (Uuid, Uuid, i64) {
    let conversation = testkit::seed_conversation(&f.pool, owner, f.machine.machine_id).await;
    sqlx::query(
        "update conversations set permission_mode=$2, parent_conversation_id=$3,
            spawn_depth=case when $3::uuid is null then 0 else 1 end,
            harness='claude_code', workdir='/tmp/project', memory_domain='work'
          where id=$1",
    )
    .bind(conversation)
    .bind(mode)
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    let execution = executions::start(&f.pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    (conversation, execution.execution_id, execution.generation)
}

async fn observe_started_delegated_execution(
    f: &mut Fixture,
    conversation: Uuid,
    execution: Uuid,
    generation: i64,
) -> pb::StartExecution {
    let machine = f.scope().machine;
    assert!(
        f.hub
            .registry
            .has_capability(machine, canterlot_hub::session::CAPABILITY_INSTRUCTIONS_V1),
        "fixture must negotiate instructions_v1"
    );
    assert!(
        f.hub
            .registry
            .has_capability(machine, canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1),
        "delegated execution requires negotiated session_tools_v1"
    );
    let expected_conversation = conversation.to_string();
    let expected_execution = execution.to_string();
    let expected_generation = u64::try_from(generation).unwrap();
    let start = tokio::time::timeout(WAIT, async {
        loop {
            let frame = f
                .peer
                .down
                .message()
                .await
                .expect("Control stream error")
                .expect("Control stream closed");
            let Some(pb::control_down::Msg::Command(command)) = frame.msg else {
                continue;
            };
            if command.execution_id != expected_execution
                || command.execution_generation != expected_generation
            {
                continue;
            }
            let Some(pb::command::Kind::StartExecution(start)) = command.kind else {
                continue;
            };
            return start;
        }
    })
    .await
    .expect("expected delegated StartExecution on authenticated Control");
    assert_eq!(start.conversation_id, expected_conversation);
    assert!(start.isolate_mcp);
    assert!(
        start
            .capabilities
            .iter()
            .any(|cap| cap == canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1),
        "StartExecution must offer session_tools_v1 to the worker"
    );
    start
}

async fn call_tool(
    f: &Fixture,
    execution: Uuid,
    generation: i64,
    tool: &str,
    args: &Value,
) -> pb::AgentCallResponse {
    let channel = Endpoint::from_shared(format!("https://{}", f.hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&f.hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut request = Request::new(pb::AgentCallRequest {
        execution_id: execution.to_string(),
        generation: u64::try_from(generation).unwrap(),
        call_id: Uuid::now_v7().to_string(),
        tool: tool.to_owned(),
        arguments_json: args.to_string(),
    });
    let mut token: tonic::metadata::MetadataValue<_> =
        format!("Bearer {}", f.machine.token).parse().unwrap();
    token.set_sensitive(true);
    request.metadata_mut().insert("authorization", token);
    WorkerDataClient::new(channel)
        .agent_call(request)
        .await
        .unwrap()
        .into_inner()
}

async fn read_ok(f: &Fixture, execution: Uuid, generation: i64, args: Value) -> Value {
    let response = call_tool(f, execution, generation, "settings.read", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    serde_json::from_str(&response.result_json).expect("settings.read json")
}

fn selector(f: &Fixture, profile: &str, harness: &str, usage_source: &str) -> Value {
    json!({
        "machine_id": f.machine.machine_id.to_string(),
        "harness": harness,
        "profile": profile,
        "usage_source": usage_source,
    })
}

fn main_selector(f: &Fixture) -> Value {
    selector(f, MAIN.0, "opencode", MAIN.1)
}

fn pwa_client(f: &Fixture) -> TestClient {
    TestClient::in_process(router(f.hub.app().clone())).as_owner()
}

async fn pwa_pair(client: &TestClient, profile: &str) -> Value {
    let response = client
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let view: Value = response.json();
    view["native_pairs"]
        .as_array()
        .expect("owner native pairs")
        .iter()
        .find(|row| row["profile"] == profile)
        .unwrap_or_else(|| panic!("pair {profile}: {view}"))
        .clone()
}

async fn pwa_confirm(client: &TestClient, pair: &Value, key: &str) -> u16 {
    let live_revision = pair["live_revision"].as_str().expect("live revision");
    client
        .send(
            Method::PUT,
            "/api/v1/go-accounts/native-pair",
            Some(key),
            Some(json!({"action": "confirm", "revision": live_revision})),
        )
        .await
        .status
        .as_u16()
}

async fn decide_with_key(
    f: &Fixture,
    conversation: Uuid,
    request: Uuid,
    behavior: &str,
    key: &str,
) -> u16 {
    let client = pwa_client(f);
    client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/requests/{request}/decision"),
            Some(key),
            Some(json!({"kind": "permission", "behavior": behavior, "message": null})),
        )
        .await
        .status
        .as_u16()
}

async fn decide(f: &Fixture, conversation: Uuid, request: Uuid, behavior: &str) -> u16 {
    let key = format!("go-pair-{request}-{behavior}");
    decide_with_key(f, conversation, request, behavior, &key).await
}

async fn request_state(f: &Fixture, request: Uuid) -> String {
    sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn pending_settings_change_job(
    f: &Fixture,
    conversation: Uuid,
    request: Uuid,
) -> (Uuid, Value) {
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending' and conversation_id=$1
            and payload->>'action'='settings_change'
          order by id",
    )
    .bind(conversation)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "expected exactly one pending settings_change job for conversation"
    );
    let (id, payload) = rows.into_iter().next().unwrap();
    assert_eq!(payload["action"], "settings_change");
    assert_eq!(payload["request_id"], json!(request.to_string()));
    let owner: Option<Uuid> = sqlx::query_scalar(
        "select conversation_id from requests
          where id=$1 and conversation_id=$2 and kind='settings_change'",
    )
    .bind(request)
    .bind(conversation)
    .fetch_optional(&f.pool)
    .await
    .unwrap();
    assert_eq!(owner, Some(conversation));
    (id, payload)
}

async fn run_settings_change_job(f: &Fixture, conversation: Uuid, request: Uuid) {
    let (id, payload) = pending_settings_change_job(f, conversation, request).await;
    let job = ClaimedJob {
        id,
        kind: JobKind::SessionTask,
        owner_id: f.scope().owner,
        conversation_id: Some(conversation),
        run_at: Utc::now(),
        payload,
        attempts: 0,
    };
    let mut tx = f.pool.begin().await.unwrap();
    let _ = session_tools::jobs::run_in_tx_with_cloud(
        &mut tx,
        &job,
        Utc::now(),
        Uuid::now_v7(),
        Some(&f.hub.registry),
        &SettleConfig::default(),
        &Thresholds::from(&ActivityConfig::default()),
        None,
        None,
        None,
        &LimitsConfig::default(),
        Duration::from_secs(60),
    )
    .await
    .expect("settings job");
    tx.commit().await.unwrap();
    sqlx::query("delete from scheduled_jobs where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
}

async fn active_approvals(f: &Fixture, profile: &str) -> i64 {
    sqlx::query_scalar(
        "select count(*) from go_native_owner_approvals
          where owner_id=$1 and profile_name=$2 and state='active'",
    )
    .bind(f.scope().owner)
    .bind(profile)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

type ApprovalRow = (
    String,
    String,
    String,
    String,
    i64,
    Option<Uuid>,
    Option<Uuid>,
    Option<Uuid>,
    i64,
    i64,
    Uuid,
);

struct ApprovalFacts {
    state: String,
    harness: String,
    profile: String,
    usage_source: String,
    attempt_floor: i64,
    owner_auto: Option<Uuid>,
    delegate_auto: Option<Uuid>,
    delegation: Option<Uuid>,
    auto_revision: i64,
    delegation_revision: i64,
    request_id: Uuid,
}

async fn approval_facts(f: &Fixture, profile: &str) -> ApprovalFacts {
    let row: ApprovalRow = sqlx::query_as(
        "select state,harness,profile_name,usage_source,attempt_floor,
                    owner_auto_grant_id,delegate_auto_grant_id,delegation_grant_id,
                    auto_revision,delegation_revision,request_id
               from go_native_owner_approvals
              where owner_id=$1 and profile_name=$2 and state='active'",
    )
    .bind(f.scope().owner)
    .bind(profile)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    ApprovalFacts {
        state: row.0,
        harness: row.1,
        profile: row.2,
        usage_source: row.3,
        attempt_floor: row.4,
        owner_auto: row.5,
        delegate_auto: row.6,
        delegation: row.7,
        auto_revision: row.8,
        delegation_revision: row.9,
        request_id: row.10,
    }
}

async fn scope_snapshot(f: &Fixture) -> (i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "select
           (select count(*) from schedules where owner_id=$1),
           (select coalesce((select routing_policy_revision from owners where id=$1), 0)),
           (select count(*) from inputs where owner_id=$1),
           (select count(*) from go_usage_snapshots where owner_id=$1),
           (select count(*) from quota_turn_assignments where owner_id=$1)",
    )
    .bind(f.scope().owner)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

fn private_markers(f: &Fixture, live_revision: &str) -> Vec<String> {
    let scope = f.scope();
    let mut markers = vec![
        live_revision.to_owned(),
        scope.owner.to_string(),
        scope.control.to_string(),
        scope.restore.to_string(),
        f.machine.token.clone(),
    ];
    for entry in catalog().entries {
        markers.push(entry.native_profile_id);
        markers.push(entry.native_revision);
    }
    for (_, profile_id, binding_revision) in source_pins() {
        markers.push(profile_id.to_string());
        markers.push(binding_revision.to_string());
    }
    markers
}

fn assert_no_markers(text: &str, markers: &[String]) {
    for marker in markers {
        assert!(
            !text.contains(marker),
            "leaked private marker {marker}: {text}"
        );
    }
}

fn generic_context(f: &Fixture) -> ToolContext {
    ToolContext {
        pool: f.pool.clone(),
        config: Arc::new(SessionToolsConfig::default()),
        memory: Arc::new(MemoryConfig::default()),
        limits: Arc::new(LimitsConfig::default()),
        settle: SettleConfig::default(),
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: Duration::from_secs(1800),
        routing_queue_horizon: Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: f.hub.registry.clone(),
        shutdown: CancellationToken::new(),
    }
}

fn generic_caller(f: &Fixture, conversation: Uuid, execution: Uuid) -> Caller {
    Caller {
        owner_id: f.scope().owner,
        conversation_id: conversation,
        execution_id: execution,
        machine_id: f.machine.machine_id,
        call_id: Uuid::now_v7(),
    }
}

async fn proposal_request(f: &Fixture, execution: Uuid, generation: i64) -> (Uuid, Value, Value) {
    let read = read_ok(
        f,
        execution,
        generation,
        json!({"setting": "go_native_pair", "go_pair": main_selector(f)}),
    )
    .await;
    let args = json!({
        "setting": "go_native_pair",
        "go_pair": main_selector(f),
        "after": {"action": "confirm"},
        "reason": "synthetic owner link",
        "base_revision": read["revision"],
        "read_proof": read["read_proof"],
        "operation_key": format!("go-pair-{}", Uuid::now_v7()),
    });
    let response = call_tool(f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(pending["status"], "pending_approval", "{pending}");
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    (request, args, read)
}

#[tokio::test]
async fn go_native_pair_direct_pwa_confirm_matches_settings_semantics() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down) = active_fixture(pool).await;
    let pwa = pwa_client(&f);
    let pair = pwa_pair(&pwa, MAIN.0).await;
    let before_scope = scope_snapshot(&f).await;
    assert_eq!(pwa_confirm(&pwa, &pair, "pwa-direct-confirm").await, 204);
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.state, "active");
    assert_eq!(facts.harness, "opencode");
    assert_eq!(facts.profile, MAIN.0);
    assert_eq!(facts.usage_source, MAIN.1);
    assert_eq!(facts.owner_auto, None);
    assert_eq!(facts.delegate_auto, None);
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.auto_revision, 0);
    assert_eq!(facts.delegation_revision, 0);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    assert!(matches!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(_)
    ));
    assert_eq!(scope_snapshot(&f).await, before_scope);
    let after_pair = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(after_pair["approved"], true);
    assert_eq!(after_pair["delegates_allowed"], false);
    assert_eq!(after_pair["owner_auto_allowed"], false);
    assert_eq!(after_pair["delegate_auto_allowed"], false);
}

#[tokio::test]
async fn go_native_pair_confirm_exact_through_authenticated_agent_call() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let pwa = pwa_client(&f);
    let before_pair = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(before_pair["approved"], false);
    let live_revision = before_pair["live_revision"].as_str().unwrap().to_owned();

    let read = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
    )
    .await;
    let markers = private_markers(&f, &live_revision);
    assert_no_markers(&read.to_string(), &markers);
    assert_eq!(read["setting"], "go_native_pair");
    assert_eq!(read["value_complete"], true);
    assert_eq!(read["value"]["linked"], false);
    assert_eq!(read["value"]["owner_chats"], false);
    assert_eq!(
        read["value"]["machine_id"],
        f.machine.machine_id.to_string()
    );
    assert_eq!(read["value"]["machine_name"], "synthetic");
    assert_eq!(read["value"]["harness"], "opencode");
    assert_eq!(read["value"]["profile"], MAIN.0);
    assert_eq!(read["value"]["usage_source"], MAIN.1);
    assert_eq!(read["value"]["delegates_allowed"], false);
    assert_eq!(read["value"]["owner_auto_allowed"], false);
    assert_eq!(read["value"]["delegate_auto_allowed"], false);
    assert_eq!(
        read["value"]["affected"],
        json!({
            "conversations": "unchanged",
            "routes": "unchanged",
            "pending_work": "unchanged",
            "schedules": "unchanged"
        })
    );
    assert_eq!(read["value"]["paid_readiness"], "not_established");
    assert!(read["revision"].is_i64());
    let proof = read["read_proof"]
        .as_str()
        .expect("complete proof")
        .to_owned();
    assert!(!proof.is_empty());

    let before_scope = scope_snapshot(&f).await;
    let proposal = json!({
        "setting": "go_native_pair",
        "go_pair": main_selector(&f),
        "after": {"action": "confirm"},
        "reason": "synthetic owner link",
        "base_revision": read["revision"],
        "read_proof": proof,
        "operation_key": "go-pair-exact-1",
    });
    let response = call_tool(&f, execution, generation, "settings.propose", &proposal).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    assert_no_markers(&response.result_json, &markers);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(pending["status"], "pending_approval");
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);

    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let payload_text = payload.to_string();
    assert_no_markers(&payload_text, &markers);
    assert_eq!(payload["setting"], "go_native_pair");
    assert_eq!(payload["before"], read["value"]);
    assert_eq!(payload["after"]["linked"], true);
    assert_eq!(payload["after"]["owner_chats"], true);
    assert_eq!(payload["after"]["machine_id"], read["value"]["machine_id"]);
    assert_eq!(
        payload["after"]["machine_name"],
        read["value"]["machine_name"]
    );
    assert_eq!(payload["after"]["harness"], "opencode");
    assert_eq!(payload["after"]["profile"], MAIN.0);
    assert_eq!(payload["after"]["usage_source"], MAIN.1);
    assert_eq!(payload["after"]["delegates_allowed"], false);
    assert_eq!(payload["after"]["owner_auto_allowed"], false);
    assert_eq!(payload["after"]["delegate_auto_allowed"], false);
    assert_eq!(payload["after"]["affected"], read["value"]["affected"]);
    assert_eq!(payload["after"]["paid_readiness"], "not_established");
    let event_payload: Value = sqlx::query_scalar(
        "select payload from events
          where kind='request_opened' and conversation_id=$1
            and payload->>'request_id'=$2
          order by scope_seq desc limit 1",
    )
    .bind(conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_no_markers(&event_payload.to_string(), &markers);

    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");

    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.state, "active");
    assert_eq!(facts.harness, "opencode");
    assert_eq!(facts.profile, MAIN.0);
    assert_eq!(facts.usage_source, MAIN.1);
    assert!(facts.attempt_floor >= 0);
    assert_eq!(facts.owner_auto, None);
    assert_eq!(facts.delegate_auto, None);
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.auto_revision, 0);
    assert_eq!(facts.delegation_revision, 0);
    let markers_with_approval = {
        let mut all = markers.clone();
        all.push(facts.request_id.to_string());
        all
    };
    assert_no_markers(&read.to_string(), &markers_with_approval);
    assert_no_markers(&payload_text, &markers_with_approval);
    assert_no_markers(&response.result_json, &markers_with_approval);
    assert!(matches!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(_)
    ));
    assert_eq!(scope_snapshot(&f).await, before_scope);

    let after_pair = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(after_pair["approved"], true);
    assert_eq!(after_pair["delegates_allowed"], false);
    assert_eq!(after_pair["owner_auto_allowed"], false);
    assert_eq!(after_pair["delegate_auto_allowed"], false);

    let retry = call_tool(&f, execution, generation, "settings.propose", &proposal).await;
    assert_eq!(retry.error_code, "", "{}", retry.error_message);
    let replay: Value = serde_json::from_str(&retry.result_json).unwrap();
    assert_eq!(replay["request_id"], request.to_string());
    assert_eq!(replay["state"], "decision_applied");
    assert_eq!(replay["replayed"], true);
    let requests_after_retry: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests_after_retry, 1);

    let mut conflict = proposal.clone();
    conflict["reason"] = json!("another synthetic reason");
    let refused = call_tool(&f, execution, generation, "settings.propose", &conflict).await;
    assert_eq!(refused.error_code, "invalid_arguments");
    assert!(refused.error_message.contains("operation_key_conflict"));
    let requests_after_conflict: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests_after_conflict, 1);

    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let denied_retry = call_tool(&f, execution, generation, "settings.propose", &proposal).await;
    assert_eq!(denied_retry.error_code, "read_only_session");
    assert!(!denied_retry.result_json.contains(MAIN.1));
    sqlx::query("update conversations set permission_mode='ask' where id=$1")
        .bind(conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let after_approved = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
    )
    .await;
    assert_eq!(after_approved.error_code, "invalid_arguments");
    assert!(after_approved.error_message.contains("not_confirmable"));
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_native_pair_owner_denial_is_idempotent_and_distinct_keys_work() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let (request, args, _read) = proposal_request(&f, execution, generation).await;
    let key = format!("go-pair-denial-{request}");
    assert_eq!(
        decide_with_key(&f, conversation, request, "deny", &key).await,
        200
    );
    assert_eq!(request_state(&f, request).await, "decision_saved");
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "declined");
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
    assert_eq!(
        decide_with_key(&f, conversation, request, "deny", &key).await,
        200
    );
    assert_eq!(request_state(&f, request).await, "declined");
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);
    let requests_after_repeat: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests_after_repeat, 1);

    let mut distinct = args;
    distinct["operation_key"] = json!("go-pair-distinct-key");
    let distinct_read = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
    )
    .await;
    distinct["base_revision"] = distinct_read["revision"].clone();
    distinct["read_proof"] = distinct_read["read_proof"].clone();
    let response = call_tool(&f, execution, generation, "settings.propose", &distinct).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let second: Value = serde_json::from_str(&response.result_json).unwrap();
    let second_request = Uuid::parse_str(second["request_id"].as_str().unwrap()).unwrap();
    assert_ne!(second_request, request);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_native_pair_refuses_forged_inputs_missing_context_and_roles() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down) = active_fixture_with_session_tools(pool).await;
    let (root_conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let read = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
    )
    .await;
    let revision = read["revision"].clone();
    let proof = read["read_proof"].clone();
    let base = json!({
        "setting": "go_native_pair",
        "go_pair": main_selector(&f),
        "after": {"action": "confirm"},
        "reason": "synthetic owner link",
        "base_revision": revision,
        "read_proof": proof,
    });
    let before_requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();

    let context = generic_context(&f);
    let caller = generic_caller(&f, root_conversation, execution);
    let error = session_tools::call(
        &context,
        &caller,
        "settings.read",
        json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::CapabilityMissing);
    let error = session_tools::call(&context, &caller, "settings.propose", base.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::CapabilityMissing);

    for (mode, parent) in [("ask", Some(root_conversation)), ("read_only", None)] {
        let (other_conversation, other_execution, other_generation) =
            reader(&f, f.scope().owner, mode, parent).await;
        if parent.is_some() {
            let _ = observe_started_delegated_execution(
                &mut f,
                other_conversation,
                other_execution,
                other_generation,
            )
            .await;
        }
        let denied_read = call_tool(
            &f,
            other_execution,
            other_generation,
            "settings.read",
            &json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
        )
        .await;
        assert_eq!(denied_read.error_code, "read_only_session");
        assert!(!denied_read.result_json.contains(MAIN.1));
        let denied_propose = call_tool(
            &f,
            other_execution,
            other_generation,
            "settings.propose",
            &base,
        )
        .await;
        assert_eq!(denied_propose.error_code, "read_only_session");
        assert!(!denied_propose.error_message.contains(MAIN.1));
    }

    let unknown = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({
            "setting": "go_native_pair",
            "go_pair": selector(&f, "missing-profile", "opencode", MAIN.1)
        }),
    )
    .await;
    assert_eq!(unknown.error_code, "invalid_arguments");
    assert!(unknown.error_message.contains("not_found"));

    for forged in [
        {
            let mut value = base.clone();
            value["after"] = json!({"action": "grant"});
            value
        },
        {
            let mut value = base.clone();
            value["after"] = json!({"action": "confirm", "owner_auto_allowed": true});
            value
        },
        {
            let mut value = base.clone();
            value["after"] = json!({"action": "confirm", "revision": "secret"});
            value
        },
        {
            let mut value = base.clone();
            value["revision"] = json!("g2secret");
            value
        },
        {
            let mut value = base.clone();
            value["actor"] = json!(f.scope().owner.to_string());
            value
        },
        {
            let mut value = base.clone();
            value["gate_enabled"] = json!(true);
            value
        },
        {
            let mut value = base.clone();
            value["go_pair"] = json!({
                "machine_id": f.machine.machine_id.to_string(),
                "harness": "opencode",
                "profile": MAIN.0,
                "usage_source": MAIN.1,
                "native_profile_id": Uuid::now_v7().to_string()
            });
            value
        },
        {
            let mut value = base.clone();
            value["base_revision"] = json!(revision.as_i64().unwrap() + 1);
            value
        },
        {
            let mut value = base.clone();
            value["reason"] = json!("sk-abcdefghijklmnop1234");
            value
        },
        {
            let mut value = base.clone();
            value["snippet_id"] = json!(Uuid::now_v7().to_string());
            value
        },
    ] {
        let response = call_tool(&f, execution, generation, "settings.propose", &forged).await;
        assert_eq!(response.error_code, "invalid_arguments", "{forged}");
    }
    for missing_proof in [None, Some(Value::Null), Some(json!("unknown-proof"))] {
        let mut value = base.clone();
        match missing_proof {
            None => {
                value.as_object_mut().unwrap().remove("read_proof");
            }
            Some(proof) => value["read_proof"] = proof,
        }
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments", "{value}");
        assert!(
            response.error_message.contains("refresh_selection"),
            "{}",
            response.error_message
        );
    }
    let unrelated = read_ok(&f, execution, generation, json!({"setting": "hibernate"})).await;
    let mut value = base.clone();
    value["read_proof"] = unrelated["read_proof"].clone();
    let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(response.error_message.contains("refresh_selection"));

    let requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests, before_requests);
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);
}

#[tokio::test]
async fn go_native_pair_disabled_gate_and_restore_mismatch_fail_closed() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
    )
    .await;
    assert_eq!(response.error_code, "capability_missing");
    assert!(!response.error_message.contains(MAIN.1));
    let requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests, 0);

    let pool2 = testkit::db().await;
    let (f2, _data_tx, _data_down) = active_fixture(pool2).await;
    let (_, execution, generation) = reader(&f2, f2.scope().owner, "ask", None).await;
    sqlx::query("update installation set restore_generation=$1")
        .bind(Uuid::now_v7())
        .execute(&f2.pool)
        .await
        .unwrap();
    let response = call_tool(
        &f2,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_native_pair", "go_pair": main_selector(&f2)}),
    )
    .await;
    assert_eq!(response.error_code, "capability_missing");
    assert_eq!(active_approvals(&f2, MAIN.0).await, 0);
}

#[tokio::test]
async fn go_native_pair_stale_target_and_role_drift_do_not_mutate() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let (request, _args, _read) = proposal_request(&f, execution, generation).await;
    sqlx::query(
        "update go_native_pair_generations set generation=generation+1
          where owner_id=$1 and machine_id=$2 and harness='opencode' and profile_name=$3",
    )
    .bind(f.scope().owner)
    .bind(f.scope().machine)
    .bind(MAIN.0)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    let rejection: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(rejection.as_deref(), Some("setting_changed"));
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);

    let pool2 = testkit::db().await;
    let (f2, _data_tx, _data_down, mut scheduler2) = isolated_active_fixture(pool2).await;
    let (conversation, execution, generation) = reader(&f2, f2.scope().owner, "ask", None).await;
    let (request, _args, _read) = proposal_request(&f2, execution, generation).await;
    assert_eq!(decide(&f2, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f2, request).await, "decision_saved");
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(conversation)
        .execute(&f2.pool)
        .await
        .unwrap();
    sqlx::query("update conversations set permission_mode='ask' where id=$1")
        .bind(conversation)
        .execute(&f2.pool)
        .await
        .unwrap();
    run_settings_change_job(&f2, conversation, request).await;
    assert_eq!(request_state(&f2, request).await, "setting_changed");
    assert_eq!(active_approvals(&f2, MAIN.0).await, 0);
    assert_eq!(f2.eligible(MAIN.0).await, Eligibility::Unapproved);
    assert!(scheduler.still_held().await);
    assert!(scheduler2.still_held().await);
    scheduler.release().await;
    scheduler2.release().await;
}

#[tokio::test]
async fn go_native_pair_deadline_passing_during_write_expires_without_mutation() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let (request, args, _read) = proposal_request(&f, execution, generation).await;
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    let before_scope = scope_snapshot(&f).await;
    sqlx::query("create sequence go_native_pair_deadline_hits")
        .execute(&f.pool)
        .await
        .unwrap();
    let before_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_native_pair_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(before_sequence, (1, false));
    let function = format!(
        "create or replace function go_native_pair_deadline_probe() returns trigger
          language plpgsql as $probe$
         begin
           perform nextval('go_native_pair_deadline_hits');
           update requests
              set expires_at = clock_timestamp() - interval '1 second'
            where id = '{request}'::uuid;
           return NEW;
         end
         $probe$",
    );
    sqlx::query(sqlx::AssertSqlSafe(function))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "create trigger go_native_pair_deadline_trigger
           before insert on go_native_owner_approvals
           for each row execute function go_native_pair_deadline_probe()",
    )
    .execute(&f.pool)
    .await
    .unwrap();

    run_settings_change_job(&f, conversation, request).await;
    let after_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_native_pair_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        after_sequence,
        (1, true),
        "writer must reach the guarded approval insert"
    );
    assert_eq!(request_state(&f, request).await, "expired");
    let total_approvals: i64 = sqlx::query_scalar(
        "select count(*) from go_native_owner_approvals where owner_id=$1 and profile_name=$2",
    )
    .bind(f.scope().owner)
    .bind(MAIN.0)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(total_approvals, 0);
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
    assert_eq!(scope_snapshot(&f).await, before_scope);

    let replay = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(replay.error_code, "", "{}", replay.error_message);
    let replay: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(replay["state"], "expired");
    assert_eq!(replay["replayed"], true);
    let sequence_after_replay: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_native_pair_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(sequence_after_replay, after_sequence);
    let total_requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(total_requests, 1);
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);

    let pool2 = testkit::db().await;
    let (f2, _data_tx2, _data_down2, mut scheduler2) = isolated_active_fixture(pool2).await;
    let (conversation2, execution2, generation2) = reader(&f2, f2.scope().owner, "ask", None).await;
    let (request2, _args2, _read2) = proposal_request(&f2, execution2, generation2).await;
    assert_eq!(decide(&f2, conversation2, request2, "allow").await, 200);
    run_settings_change_job(&f2, conversation2, request2).await;
    assert_eq!(request_state(&f2, request2).await, "decision_applied");
    assert_eq!(active_approvals(&f2, MAIN.0).await, 1);
    assert!(scheduler.still_held().await);
    assert!(scheduler2.still_held().await);
    scheduler.release().await;
    scheduler2.release().await;
}

#[tokio::test]
async fn go_native_pair_delayed_expiry_and_restore_change_block_write() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let (request, _args, _read) = proposal_request(&f, execution, generation).await;
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    sqlx::query(
        "update requests set expires_at=clock_timestamp() - interval '1 second' where id=$1",
    )
    .bind(request)
    .execute(&f.pool)
    .await
    .unwrap();
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "expired");
    assert_eq!(active_approvals(&f, MAIN.0).await, 0);

    let pool2 = testkit::db().await;
    let (f2, _data_tx, _data_down, mut scheduler2) = isolated_active_fixture(pool2).await;
    let (conversation, execution, generation) = reader(&f2, f2.scope().owner, "ask", None).await;
    let (request, _args, _read) = proposal_request(&f2, execution, generation).await;
    assert_eq!(decide(&f2, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f2, request).await, "decision_saved");
    sqlx::query("update installation set restore_generation=$1")
        .bind(Uuid::now_v7())
        .execute(&f2.pool)
        .await
        .unwrap();
    run_settings_change_job(&f2, conversation, request).await;
    assert_eq!(request_state(&f2, request).await, "setting_changed");
    assert_eq!(active_approvals(&f2, MAIN.0).await, 0);
    assert_eq!(f2.eligible(MAIN.0).await, Eligibility::Unapproved);
    assert!(scheduler.still_held().await);
    assert!(scheduler2.still_held().await);
    scheduler.release().await;
    scheduler2.release().await;
}

async fn go_action_read_response(
    f: &Fixture,
    execution: Uuid,
    generation: i64,
    action: &str,
) -> pb::AgentCallResponse {
    call_tool(
        f,
        execution,
        generation,
        "settings.read",
        &json!({
            "setting": "go_native_pair",
            "go_pair": main_selector(f),
            "go_action": action,
        }),
    )
    .await
}

async fn go_action_read_ok(f: &Fixture, execution: Uuid, generation: i64, action: &str) -> Value {
    let response = go_action_read_response(f, execution, generation, action).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    serde_json::from_str(&response.result_json).expect("action read json")
}

fn go_action_args(f: &Fixture, action: &str, read: &Value, operation_key: &str) -> Value {
    json!({
        "setting": "go_native_pair",
        "go_pair": main_selector(f),
        "after": {"action": action},
        "reason": "synthetic native pair action",
        "base_revision": read["revision"],
        "read_proof": read["read_proof"],
        "operation_key": operation_key,
    })
}

async fn go_action_propose(
    f: &Fixture,
    execution: Uuid,
    generation: i64,
    args: &Value,
) -> pb::AgentCallResponse {
    call_tool(f, execution, generation, "settings.propose", args).await
}

async fn approve_main_pair(
    f: &Fixture,
    conversation: Uuid,
    execution: Uuid,
    generation: i64,
) -> Uuid {
    let (request, _args, _read) = proposal_request(f, execution, generation).await;
    assert_eq!(decide(f, conversation, request, "allow").await, 200);
    run_settings_change_job(f, conversation, request).await;
    assert_eq!(request_state(f, request).await, "decision_applied");
    request
}

async fn pwa_action(client: &TestClient, pair: &Value, action: &str, key: &str) -> u16 {
    let field = if matches!(
        action,
        "confirm" | "grant" | "grant_owner_auto" | "grant_delegate_auto"
    ) {
        "live_revision"
    } else {
        "revision"
    };
    let revision = pair[field].as_str().expect("decision revision");
    let response = client
        .send(
            Method::PUT,
            "/api/v1/go-accounts/native-pair",
            Some(key),
            Some(json!({"action": action, "revision": revision})),
        )
        .await;
    let status = response.status.as_u16();
    if status != 204 {
        let body: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        let safe = |value: Option<&str>| {
            value
                .unwrap_or("unknown")
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
                .take(64)
                .collect::<String>()
        };
        let code = safe(body.pointer("/error/code").and_then(Value::as_str));
        let reason = safe(
            body.pointer("/error/details/reason")
                .and_then(Value::as_str),
        );
        eprintln!(
            "unexpected native-pair action status for {action}: {status} code={code} reason={reason}"
        );
    }
    status
}

async fn disconnect_control(f: &mut Fixture) {
    let (tx, _rx) = mpsc::channel(1);
    let old = std::mem::replace(&mut f.peer.tx, tx);
    drop(old);
    tokio::time::timeout(WAIT, async {
        loop {
            if f.hub.registry.connection_id(f.machine.machine_id).is_none() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("control disconnected");
}

fn action_private_markers(f: &Fixture, pair: &Value, approval_request: Uuid) -> Vec<String> {
    let live_revision = pair["live_revision"].as_str().expect("pwa live revision");
    let mut markers = private_markers(f, live_revision);
    markers.push(pair["revision"].as_str().expect("pwa revision").to_owned());
    markers.push(approval_request.to_string());
    markers
}

#[tokio::test]
async fn go_native_pair_actions_cover_all_six_and_preserve_scope() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation_a, execution_a, generation_a) =
        reader(&f, f.scope().owner, "ask", None).await;
    let (conversation_b, execution_b, generation_b) =
        reader(&f, f.scope().owner, "ask", None).await;
    let before_scope = scope_snapshot(&f).await;
    let pwa = pwa_client(&f);
    approve_main_pair(&f, conversation_a, execution_a, generation_a).await;
    let pair = pwa_pair(&pwa, MAIN.0).await;
    let facts = approval_facts(&f, MAIN.0).await;
    let markers = action_private_markers(&f, &pair, facts.request_id);
    let mut delegation_revision = 0;
    let mut auto_revision = 0;
    let steps: [(&str, bool, bool, bool, i64, i64); 8] = [
        ("grant", true, false, false, 1, 0),
        ("revoke", false, false, false, 2, 0),
        ("grant_owner_auto", false, true, false, 2, 1),
        ("grant_delegate_auto", false, true, true, 2, 2),
        ("grant", true, true, true, 3, 2),
        ("revoke_owner_auto", true, false, true, 3, 3),
        ("revoke_delegate_auto", true, false, false, 3, 4),
        ("revoke", false, false, false, 4, 4),
    ];
    let mut expected_requests = 1;
    for (index, (action, delegates, owner_auto, delegate_auto, next_delegation, next_auto)) in
        steps.into_iter().enumerate()
    {
        let actor = if index < 4 { "a" } else { "b" };
        let (conversation, execution, generation) = if index < 4 {
            (conversation_a, execution_a, generation_a)
        } else {
            (conversation_b, execution_b, generation_b)
        };
        let read = go_action_read_ok(&f, execution, generation, action).await;
        assert_no_markers(&read.to_string(), &markers);
        assert_eq!(read["setting"], "go_native_pair");
        assert_eq!(read["value"]["action"], action);
        assert_eq!(read["value"]["linked"], true);
        assert_eq!(read["value"]["owner_chats"], true);
        assert_eq!(
            read["value"]["delegates_allowed"],
            matches!(index, 1 | 5..=7),
            "before state for {action}"
        );
        assert_eq!(
            read["value"]["owner_auto_allowed"],
            matches!(index, 3..=5),
            "before owner auto for {action}"
        );
        assert_eq!(
            read["value"]["delegate_auto_allowed"],
            matches!(index, 4..=6),
            "before delegate auto for {action}"
        );
        assert_eq!(read["saved"], read["value"]);
        assert_eq!(read["value"]["delegation_revision"], delegation_revision);
        assert_eq!(read["value"]["auto_revision"], auto_revision);
        assert_eq!(
            read["value"]["affected"],
            json!({
                "conversations": "unchanged",
                "routes": "unchanged",
                "pending_work": "unchanged",
                "schedules": "unchanged"
            })
        );
        assert_eq!(read["value"]["paid_readiness"], "not_established");
        assert_eq!(read["effective"]["paid_readiness"], "not_established");
        assert_eq!(
            read["effective"]["delegates_allowed"],
            read["value"]["delegates_allowed"]
        );
        assert_eq!(read["effective"]["live"]["known"], true);
        assert_eq!(read["effective"]["live"]["preview_available"], true);
        assert!(read["revision"].as_i64().is_some());
        assert!(
            read["read_proof"]
                .as_str()
                .is_some_and(|proof| !proof.is_empty())
        );

        let key = format!("action-{actor}-{index}-{conversation}-{action}");
        let args = go_action_args(&f, action, &read, &key);
        let response = go_action_propose(&f, execution, generation, &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        assert_no_markers(&response.result_json, &markers);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        assert_eq!(pending["status"], "pending_approval");
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        expected_requests += 1;
        let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
            .bind(request)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_no_markers(&payload.to_string(), &markers);
        assert_eq!(payload["setting"], "go_native_pair");
        assert_eq!(payload["before"], read["value"]);
        assert_eq!(payload["after"]["action"], action);
        assert_eq!(payload["after"]["linked"], true);
        assert_eq!(payload["after"]["delegates_allowed"], delegates);
        assert_eq!(payload["after"]["owner_auto_allowed"], owner_auto);
        assert_eq!(payload["after"]["delegate_auto_allowed"], delegate_auto);
        assert_eq!(payload["after"]["delegation_revision"], next_delegation);
        assert_eq!(payload["after"]["auto_revision"], next_auto);
        assert_eq!(
            payload["after"]["effect"]["delegate_chats"],
            if delegates { "allowed" } else { "blocked" }
        );
        assert_eq!(
            payload["after"]["effect"]["owner_auto"],
            if owner_auto { "enabled" } else { "disabled" }
        );
        assert_eq!(
            payload["after"]["effect"]["delegate_auto"],
            if delegate_auto { "enabled" } else { "disabled" }
        );
        assert_eq!(
            payload["after"]["effect"]["delegate_auto_without_delegate_access"],
            delegate_auto && !delegates
        );
        assert_eq!(payload["after"]["affected"], read["value"]["affected"]);
        assert_eq!(payload["after"]["paid_readiness"], "not_established");
        let event_payload: Value = sqlx::query_scalar(
            "select payload from events
              where kind='request_opened' and conversation_id=$1
                and payload->>'request_id'=$2
              order by scope_seq desc limit 1",
        )
        .bind(conversation)
        .bind(request.to_string())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_no_markers(&event_payload.to_string(), &markers);
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        assert_eq!(request_state(&f, request).await, "decision_saved");
        assert_eq!(active_approvals(&f, MAIN.0).await, 1);
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "decision_applied");
        let updated = approval_facts(&f, MAIN.0).await;
        assert_eq!(updated.delegation.is_some(), delegates);
        assert_eq!(updated.owner_auto.is_some(), owner_auto);
        assert_eq!(updated.delegate_auto.is_some(), delegate_auto);
        assert_eq!(updated.delegation_revision, next_delegation);
        assert_eq!(updated.auto_revision, next_auto);
        assert_eq!(active_approvals(&f, MAIN.0).await, 1);
        delegation_revision = next_delegation;
        auto_revision = next_auto;

        let retry = go_action_propose(&f, execution, generation, &args).await;
        assert_eq!(retry.error_code, "", "{}", retry.error_message);
        let replay: Value = serde_json::from_str(&retry.result_json).unwrap();
        assert_eq!(replay["request_id"], request.to_string());
        assert_eq!(replay["state"], "decision_applied");
        assert_eq!(replay["replayed"], true);
        if index == 0 {
            let mut conflict = args.clone();
            conflict["reason"] = json!("different synthetic action reason");
            let refused = go_action_propose(&f, execution, generation, &conflict).await;
            assert_eq!(refused.error_code, "invalid_arguments");
            assert!(refused.error_message.contains("operation_key_conflict"));
        }
        if index == 0 {
            let noop = go_action_read_response(&f, execution, generation, "grant").await;
            assert_eq!(noop.error_code, "invalid_arguments");
            assert!(noop.error_message.contains("go_native_pair_action_noop"));
        }
        if action == "grant_owner_auto" {
            let noop = go_action_read_response(&f, execution, generation, action).await;
            assert_eq!(noop.error_code, "invalid_arguments");
            assert!(noop.error_message.contains("go_native_pair_action_noop"));
        }
        if action == "grant_delegate_auto" {
            let noop = go_action_read_response(&f, execution, generation, action).await;
            assert_eq!(noop.error_code, "invalid_arguments");
            assert!(noop.error_message.contains("go_native_pair_action_noop"));
        }
        if index == 3 {
            let rate_read = go_action_read_ok(&f, execution_a, generation_a, "grant").await;
            let rate_args = go_action_args(&f, "grant", &rate_read, "action-rate-limited-a");
            let refused = go_action_propose(&f, execution_a, generation_a, &rate_args).await;
            assert_eq!(
                refused.error_code, "rate_limited",
                "{}",
                refused.error_message
            );
            assert!(
                refused
                    .error_message
                    .contains("5 settings proposals in the last hour"),
                "{}",
                refused.error_message
            );
            let a_requests: i64 =
                sqlx::query_scalar("select count(*) from requests where conversation_id=$1")
                    .bind(conversation_a)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
            assert_eq!(a_requests, 5);
            let unchanged = approval_facts(&f, MAIN.0).await;
            assert_eq!(unchanged.delegation, None);
            assert!(unchanged.owner_auto.is_some());
            assert!(unchanged.delegate_auto.is_some());
            assert_eq!(unchanged.delegation_revision, 2);
            assert_eq!(unchanged.auto_revision, 2);
            assert_eq!(active_approvals(&f, MAIN.0).await, 1);
        }
    }
    let final_pair = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(final_pair["approved"], true);
    assert_eq!(final_pair["delegates_allowed"], false);
    assert_eq!(final_pair["owner_auto_allowed"], false);
    assert_eq!(final_pair["delegate_auto_allowed"], false);
    assert_eq!(final_pair["delegation_revision"], 4);
    let final_facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(final_facts.auto_revision, 4);
    assert_eq!(scope_snapshot(&f).await, before_scope);
    assert!(matches!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(_)
    ));
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    for action in ["revoke", "revoke_owner_auto", "revoke_delegate_auto"] {
        let noop = go_action_read_response(&f, execution_b, generation_b, action).await;
        assert_eq!(noop.error_code, "invalid_arguments");
        assert!(noop.error_message.contains("go_native_pair_action_noop"));
    }
    let confirm_read = call_tool(
        &f,
        execution_b,
        generation_b,
        "settings.read",
        &json!({"setting": "go_native_pair", "go_pair": main_selector(&f)}),
    )
    .await;
    assert_eq!(confirm_read.error_code, "invalid_arguments");
    assert!(confirm_read.error_message.contains("not_confirmable"));
    let a_requests: i64 =
        sqlx::query_scalar("select count(*) from requests where conversation_id=$1")
            .bind(conversation_a)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let b_requests: i64 =
        sqlx::query_scalar("select count(*) from requests where conversation_id=$1")
            .bind(conversation_b)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!((a_requests, b_requests), (5, 4));
    let total_requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(total_requests, expected_requests);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_native_pair_actions_match_pwa_decision_fields() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let pwa = pwa_client(&f);
    approve_main_pair(&f, conversation, execution, generation).await;
    let initial = pwa_pair(&pwa, MAIN.0).await;

    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "pwa-parity-grant");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    let granted = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(granted["delegates_allowed"], true);
    assert_eq!(granted["delegation_revision"], 1);
    assert_eq!(
        pwa_action(&pwa, &granted, "revoke", "pwa-revoke").await,
        204
    );
    let revoked = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(revoked["delegates_allowed"], false);
    assert_eq!(revoked["delegation_revision"], 2);
    assert_eq!(
        pwa_action(&pwa, &revoked, "grant_owner_auto", "pwa-owner-auto").await,
        204
    );
    let owner_auto = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(owner_auto["owner_auto_allowed"], true);
    assert_eq!(owner_auto["delegates_allowed"], false);
    assert_eq!(approval_facts(&f, MAIN.0).await.auto_revision, 1);
    let read = go_action_read_ok(&f, execution, generation, "revoke_owner_auto").await;
    assert_eq!(read["value"]["owner_auto_allowed"], true);
    let args = go_action_args(&f, "revoke_owner_auto", &read, "settings-owner-auto-off");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    let owner_auto_off = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(owner_auto_off["owner_auto_allowed"], false);
    assert_eq!(approval_facts(&f, MAIN.0).await.auto_revision, 2);
    assert_eq!(
        pwa_action(
            &pwa,
            &owner_auto_off,
            "grant_delegate_auto",
            "pwa-delegate-auto"
        )
        .await,
        204
    );
    let delegate_auto = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(delegate_auto["delegate_auto_allowed"], true);
    assert_eq!(delegate_auto["delegates_allowed"], false);
    assert_eq!(approval_facts(&f, MAIN.0).await.auto_revision, 3);
    let read = go_action_read_ok(&f, execution, generation, "revoke_delegate_auto").await;
    assert_eq!(read["value"]["delegate_auto_allowed"], true);
    let args = go_action_args(
        &f,
        "revoke_delegate_auto",
        &read,
        "settings-delegate-auto-off",
    );
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    let final_pair = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(final_pair["delegate_auto_allowed"], false);
    assert_eq!(final_pair["delegates_allowed"], false);
    assert_eq!(approval_facts(&f, MAIN.0).await.auto_revision, 4);
    assert_eq!(initial["delegation_revision"], 0);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_native_pair_actions_reject_forged_cross_action_and_untrusted() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, mut scheduler) =
        isolated_active_fixture_with_session_tools(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    approve_main_pair(&f, conversation, execution, generation).await;
    let pair = pwa_pair(&pwa_client(&f), MAIN.0).await;
    let facts = approval_facts(&f, MAIN.0).await;
    let markers = action_private_markers(&f, &pair, facts.request_id);
    let before_requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let before_scope = scope_snapshot(&f).await;

    let read_grant = go_action_read_ok(&f, execution, generation, "grant").await;
    assert_no_markers(&read_grant.to_string(), &markers);
    let read_owner_auto = go_action_read_ok(&f, execution, generation, "grant_owner_auto").await;
    let mut cross = go_action_args(&f, "grant_owner_auto", &read_owner_auto, "cross-action");
    cross["read_proof"] = read_grant["read_proof"].clone();
    let response = go_action_propose(&f, execution, generation, &cross).await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(
        response.error_message.contains("refresh_selection"),
        "{}",
        response.error_message
    );
    let mut cross_confirm = go_action_args(&f, "grant", &read_grant, "cross-confirm");
    cross_confirm["after"] = json!({"action": "confirm"});
    let response = go_action_propose(&f, execution, generation, &cross_confirm).await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(response.error_message.contains("not_confirmable"));

    for forged_after in [
        json!({"action": "grant", "delegates_allowed": true}),
        json!({"action": "grant", "revision": "secret"}),
        json!({"action": "grant_owner_auto", "owner_auto_allowed": true}),
        json!({"action": "disable"}),
        json!({"action": "confirm", "revision": "secret"}),
        json!({}),
    ] {
        let mut forged = go_action_args(&f, "grant", &read_grant, "forged-after");
        forged["after"] = forged_after;
        let response = go_action_propose(&f, execution, generation, &forged).await;
        assert_eq!(response.error_code, "invalid_arguments", "{forged}");
    }
    for field in [
        "revision",
        "actor",
        "approval_id",
        "saved_revision",
        "go_action",
        "gate_enabled",
    ] {
        let mut forged = go_action_args(&f, "grant", &read_grant, "forged-top");
        forged[field] = json!("secret");
        let response = go_action_propose(&f, execution, generation, &forged).await;
        assert_eq!(response.error_code, "invalid_arguments", "{forged}");
    }
    let mut forged_pair = go_action_args(&f, "grant", &read_grant, "forged-pair");
    forged_pair["go_pair"]["native_profile_id"] = json!(Uuid::now_v7().to_string());
    let response = go_action_propose(&f, execution, generation, &forged_pair).await;
    assert_eq!(response.error_code, "invalid_arguments");

    for (arguments, label) in [
        (
            json!({"setting": "hibernate", "go_action": "grant"}),
            "unrelated setting",
        ),
        (
            json!({
                "setting": "go_profiles",
                "go_account": MAIN.1,
                "go_action": "grant"
            }),
            "go_profiles",
        ),
        (json!({"go_action": "grant"}), "no setting"),
        (
            json!({
                "setting": "go_native_pair",
                "go_pair": main_selector(&f),
                "go_action": "confirm"
            }),
            "confirm action",
        ),
        (
            json!({
                "setting": "go_native_pair",
                "go_pair": main_selector(&f),
                "go_action": "disable"
            }),
            "disable action",
        ),
    ] {
        let response = call_tool(&f, execution, generation, "settings.read", &arguments).await;
        assert_eq!(response.error_code, "invalid_arguments", "{label}");
    }
    for action in ["revoke", "revoke_owner_auto", "revoke_delegate_auto"] {
        let noop = go_action_read_response(&f, execution, generation, action).await;
        assert_eq!(noop.error_code, "invalid_arguments", "{action}");
        assert!(noop.error_message.contains("go_native_pair_action_noop"));
        assert!(!noop.error_message.contains(MAIN.1));
    }

    let context = generic_context(&f);
    let caller = generic_caller(&f, conversation, execution);
    let error = session_tools::call(
        &context,
        &caller,
        "settings.read",
        json!({
            "setting": "go_native_pair",
            "go_pair": main_selector(&f),
            "go_action": "grant"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::CapabilityMissing);
    let error = session_tools::call(
        &context,
        &caller,
        "settings.propose",
        go_action_args(&f, "grant", &read_grant, "untrusted-generic"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::CapabilityMissing);

    for (mode, parent) in [("ask", Some(conversation)), ("read_only", None)] {
        let (other_conversation, other_execution, other_generation) =
            reader(&f, f.scope().owner, mode, parent).await;
        if parent.is_some() {
            observe_started_delegated_execution(
                &mut f,
                other_conversation,
                other_execution,
                other_generation,
            )
            .await;
        }
        let denied = call_tool(
            &f,
            other_execution,
            other_generation,
            "settings.read",
            &json!({
                "setting": "go_native_pair",
                "go_pair": main_selector(&f),
                "go_action": "grant"
            }),
        )
        .await;
        assert_eq!(denied.error_code, "read_only_session", "{mode}");
        assert!(!denied.error_message.contains(MAIN.1));
        let denied = call_tool(
            &f,
            other_execution,
            other_generation,
            "settings.propose",
            &go_action_args(&f, "grant", &read_grant, "untrusted-delegated"),
        )
        .await;
        assert_eq!(denied.error_code, "read_only_session", "{mode}");
        assert!(!denied.error_message.contains(MAIN.1));
    }

    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "role-drift");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update conversations set permission_mode='ask' where id=$1")
        .bind(conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.delegation_revision, 0);

    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "expiry");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    sqlx::query(
        "update requests set expires_at=clock_timestamp() - interval '1 second' where id=$1",
    )
    .bind(request)
    .execute(&f.pool)
    .await
    .unwrap();
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "expired");
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.delegation_revision, 0);

    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "aba");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    let (pending_id, pending_payload) =
        pending_settings_change_job(&f, conversation, request).await;
    assert_eq!(pending_payload["request_id"], request.to_string());
    let pwa = pwa_client(&f);
    let saved = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(saved["approved"], true);
    assert_eq!(saved["delegates_allowed"], false);
    assert_eq!(saved["owner_auto_allowed"], false);
    assert_eq!(saved["delegate_auto_allowed"], false);
    assert_eq!(saved["delegation_revision"], 0);
    assert!(saved["live_revision"].as_str().is_some());
    assert_eq!(pwa_action(&pwa, &saved, "grant", "aba-grant").await, 204);
    let enabled = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(enabled["delegates_allowed"], true);
    assert_eq!(enabled["delegation_revision"], 1);
    assert_eq!(
        pwa_action(&pwa, &enabled, "revoke", "aba-revoke").await,
        204
    );
    let revoked = pwa_pair(&pwa, MAIN.0).await;
    assert_eq!(revoked["delegates_allowed"], false);
    assert_eq!(revoked["delegation_revision"], 2);
    assert_eq!(revoked["owner_auto_allowed"], false);
    assert_eq!(revoked["delegate_auto_allowed"], false);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    let (still_pending_id, still_pending_payload) =
        pending_settings_change_job(&f, conversation, request).await;
    assert_eq!(still_pending_id, pending_id);
    assert_eq!(still_pending_payload["request_id"], request.to_string());
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.delegation_revision, 2);
    assert_eq!(facts.auto_revision, 0);

    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "generation");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    let generation_update = sqlx::query(
        "update go_native_pair_generations set generation=generation+1
          where owner_id=$1 and machine_id=$2 and harness='opencode' and profile_name=$3",
    )
    .bind(f.scope().owner)
    .bind(f.scope().machine)
    .bind(MAIN.0)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(generation_update.rows_affected(), 1);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.delegation_revision, 2);
    assert_eq!(scope_snapshot(&f).await, before_scope);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    let after_requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(after_requests > before_requests);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_native_pair_grant_action_goes_stale_when_target_disconnects() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, mut scheduler) =
        isolated_active_fixture_with_session_tools(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    approve_main_pair(&f, conversation, execution, generation).await;
    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "stale-offline-grant");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    disconnect_control(&mut f).await;
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.delegation_revision, 0);
    let replay = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(replay.error_code, "", "{}", replay.error_message);
    let replay: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(replay["state"], "setting_changed");
    assert_eq!(replay["replayed"], true);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    let offline = go_action_read_response(&f, execution, generation, "grant").await;
    assert_eq!(offline.error_code, "invalid_arguments");
    assert!(
        offline
            .error_message
            .contains("go_native_pair_action_unavailable")
    );
    assert!(!offline.error_message.contains(MAIN.1));
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_native_pair_revoke_action_works_offline_and_blocks_grant() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, mut scheduler) =
        isolated_active_fixture_with_session_tools(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    approve_main_pair(&f, conversation, execution, generation).await;
    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "online-grant");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    let facts = approval_facts(&f, MAIN.0).await;
    assert!(facts.delegation.is_some());
    assert_eq!(facts.delegation_revision, 1);

    disconnect_control(&mut f).await;
    let read = go_action_read_ok(&f, execution, generation, "revoke").await;
    assert_eq!(read["value"]["action"], "revoke");
    assert_eq!(read["value"]["delegates_allowed"], true);
    assert_eq!(read["effective"]["delegates_allowed"], true);
    assert_eq!(read["effective"]["live"]["known"], false);
    assert!(read["effective"]["live"]["preview_available"].is_null());
    assert_eq!(read["effective"]["paid_readiness"], "not_established");
    let args = go_action_args(&f, "revoke", &read, "offline-revoke");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.delegation_revision, 2);
    assert_eq!(facts.auto_revision, 0);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    let offline = go_action_read_response(&f, execution, generation, "grant").await;
    assert_eq!(offline.error_code, "invalid_arguments");
    assert!(
        offline
            .error_message
            .contains("go_native_pair_action_unavailable")
    );
    let noop = go_action_read_response(&f, execution, generation, "revoke").await;
    assert_eq!(noop.error_code, "invalid_arguments");
    assert!(noop.error_message.contains("go_native_pair_action_noop"));
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_native_pair_actions_deadline_during_write_rolls_back() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = isolated_active_fixture(pool).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let confirm_request = approve_main_pair(&f, conversation, execution, generation).await;
    let note_payload: Option<Value> = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where kind='session_task' and state='pending' and conversation_id=$1
            and payload->>'action'='note' and payload->>'dedupe_key'=$2
          order by id limit 1",
    )
    .bind(conversation)
    .bind(format!("settings_change:{confirm_request}"))
    .fetch_optional(&f.pool)
    .await
    .unwrap();
    let note_payload = note_payload.expect("prior confirm outcome note must be queued");
    assert_eq!(note_payload["action"], "note");
    assert_eq!(
        note_payload["dedupe_key"],
        format!("settings_change:{confirm_request}")
    );
    let initial = approval_facts(&f, MAIN.0).await;
    let approval_id = initial.request_id;
    assert_eq!(initial.state, "active");
    assert_eq!(initial.delegation, None);
    assert_eq!(initial.owner_auto, None);
    assert_eq!(initial.delegate_auto, None);
    assert_eq!(initial.delegation_revision, 0);
    assert_eq!(initial.auto_revision, 0);
    let owner = f.scope().owner;
    let before_scope = scope_snapshot(&f).await;
    assert_eq!(
        before_scope.2, 0,
        "no input may be delivered before manual job"
    );
    let read = go_action_read_ok(&f, execution, generation, "grant").await;
    let args = go_action_args(&f, "grant", &read, "deadline-action-grant");
    let response = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");

    sqlx::query("create sequence go_native_pair_action_deadline_hits")
        .execute(&f.pool)
        .await
        .unwrap();
    let before_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_native_pair_action_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(before_sequence, (1, false));
    let function = format!(
        "create or replace function go_native_pair_action_deadline_probe() returns trigger
          language plpgsql as $probe$
         begin
           perform nextval('go_native_pair_action_deadline_hits');
           update requests
              set expires_at = clock_timestamp() - interval '1 second'
            where id = '{request}'::uuid;
           return NEW;
         end
         $probe$",
    );
    sqlx::query(sqlx::AssertSqlSafe(function))
        .execute(&f.pool)
        .await
        .unwrap();
    let trigger = format!(
        "create trigger go_native_pair_action_deadline_trigger
           before update of delegation_grant_id on go_native_owner_approvals
           for each row
           when (old.request_id = '{approval_id}'::uuid
             and old.owner_id = '{owner}'::uuid
             and old.state = 'active'
             and old.delegation_grant_id is distinct from new.delegation_grant_id)
           execute function go_native_pair_action_deadline_probe()",
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger))
        .execute(&f.pool)
        .await
        .unwrap();

    run_settings_change_job(&f, conversation, request).await;
    let after_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_native_pair_action_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        after_sequence,
        (1, true),
        "permission writer must reach the real grant column update"
    );
    assert_eq!(request_state(&f, request).await, "expired");
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.request_id, approval_id);
    assert_eq!(facts.state, "active");
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.owner_auto, None);
    assert_eq!(facts.delegate_auto, None);
    assert_eq!(facts.delegation_revision, 0);
    assert_eq!(facts.auto_revision, 0);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    let total_approvals: i64 = sqlx::query_scalar(
        "select count(*) from go_native_owner_approvals where owner_id=$1 and profile_name=$2",
    )
    .bind(owner)
    .bind(MAIN.0)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(total_approvals, 1);
    assert_eq!(scope_snapshot(&f).await, before_scope);

    let replay = go_action_propose(&f, execution, generation, &args).await;
    assert_eq!(replay.error_code, "", "{}", replay.error_message);
    let replay: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(replay["request_id"], request.to_string());
    assert_eq!(replay["state"], "expired");
    assert_eq!(replay["replayed"], true);
    let sequence_after_replay: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_native_pair_action_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(sequence_after_replay, after_sequence);
    let facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(facts.request_id, approval_id);
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.delegation_revision, 0);
    assert_eq!(facts.auto_revision, 0);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    assert_eq!(scope_snapshot(&f).await, before_scope);

    let denied_read = go_action_read_ok(&f, execution, generation, "grant").await;
    let denied_args = go_action_args(&f, "grant", &denied_read, "owner-denied-grant");
    let denied_response = go_action_propose(&f, execution, generation, &denied_args).await;
    assert_eq!(
        denied_response.error_code, "",
        "{}",
        denied_response.error_message
    );
    let denied_pending: Value = serde_json::from_str(&denied_response.result_json).unwrap();
    let denied_request = Uuid::parse_str(denied_pending["request_id"].as_str().unwrap()).unwrap();
    let deny_key = format!("go-pair-{denied_request}-deny");
    assert_eq!(
        decide_with_key(&f, conversation, denied_request, "deny", &deny_key).await,
        200
    );
    assert_eq!(request_state(&f, denied_request).await, "decision_saved");
    run_settings_change_job(&f, conversation, denied_request).await;
    assert_eq!(request_state(&f, denied_request).await, "declined");
    let denied_facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(denied_facts.request_id, approval_id);
    assert_eq!(denied_facts.state, "active");
    assert_eq!(denied_facts.delegation, None);
    assert_eq!(denied_facts.owner_auto, None);
    assert_eq!(denied_facts.delegate_auto, None);
    assert_eq!(denied_facts.delegation_revision, 0);
    assert_eq!(denied_facts.auto_revision, 0);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    let requests_after_denial: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(scope_snapshot(&f).await, before_scope);

    assert_eq!(
        decide_with_key(&f, conversation, denied_request, "deny", &deny_key).await,
        200
    );
    assert_eq!(request_state(&f, denied_request).await, "declined");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from requests")
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        requests_after_denial
    );
    let denied_replay = go_action_propose(&f, execution, generation, &denied_args).await;
    assert_eq!(
        denied_replay.error_code, "",
        "{}",
        denied_replay.error_message
    );
    let denied_replay: Value = serde_json::from_str(&denied_replay.result_json).unwrap();
    assert_eq!(denied_replay["request_id"], denied_request.to_string());
    assert_eq!(denied_replay["state"], "declined");
    assert_eq!(denied_replay["replayed"], true);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from requests")
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        requests_after_denial
    );
    let final_facts = approval_facts(&f, MAIN.0).await;
    assert_eq!(final_facts.request_id, approval_id);
    assert_eq!(final_facts.state, "active");
    assert_eq!(final_facts.delegation, None);
    assert_eq!(final_facts.owner_auto, None);
    assert_eq!(final_facts.delegate_auto, None);
    assert_eq!(final_facts.delegation_revision, 0);
    assert_eq!(final_facts.auto_revision, 0);
    assert_eq!(active_approvals(&f, MAIN.0).await, 1);
    let sequence_after_deny: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_native_pair_action_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(sequence_after_deny, after_sequence);
    assert_eq!(scope_snapshot(&f).await, before_scope);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}
fn recovery_launch_declarations() -> pb::GoDeclarations {
    let (_, profile, revision) = source_pins()
        .into_iter()
        .find(|(account, _, _)| account.as_str() == "usage-main")
        .expect("usage-main pin");
    let mut declarations = declarations();
    declarations.launches.push(pb::GoLaunchDeclaration {
        harness: "opencode".into(),
        account: "usage-main".into(),
        profile_id: profile.to_string(),
        binding_revision: revision.to_string(),
        catalog_state: pb::GoCatalogState::Ready as i32,
        models: vec![MODEL.into()],
        model_details: vec![model(MODEL, &["medium", "high"], "medium")],
    });
    declarations
}

async fn recovery_preview(f: &Fixture, account: &str, machine: Uuid) -> Value {
    let response = pwa_client(f)
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(json!({
                "kind": "recovery",
                "account": account,
                "polling_machine_id": machine.to_string(),
            })),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "recovery preview failed: {}",
        String::from_utf8_lossy(&response.body)
    );
    response.json()
}

async fn recovery_confirm(
    f: &Fixture,
    account: &str,
    machine: Uuid,
    key: &str,
    same_subscription: bool,
) -> (u16, Value) {
    let preview = recovery_preview(f, account, machine).await;
    assert_eq!(preview["blockers"], json!([]), "{preview}");
    let response = pwa_client(f)
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some(key),
            Some(json!({
                "kind": "recovery",
                "account": account,
                "preview_id": preview["preview_id"],
                "confirmation_id": preview["confirmation_id"],
                "expected": preview["expected"],
                "same_subscription": same_subscription,
            })),
        )
        .await;
    let status = response.status.as_u16();
    let value = response.json::<Value>();
    (status, value)
}

#[tokio::test]
async fn recovered_pair_native_confirmation_matches_owner_allow_without_implicit_grants() {
    let pool = testkit::db().await;
    let mut scheduler = acquire_manual_scheduler(&pool).await;
    let mut catalog = catalog();
    let pi_entry = catalog
        .entries
        .iter_mut()
        .find(|entry| {
            entry.profile_name == PI.0 && entry.harness == "pi" && entry.usage_source == PI.1
        })
        .expect("native-pi catalog entry");
    pi_entry
        .models
        .push(model(MODEL, &["medium", "high"], "medium"));
    let (mut f, _data_tx, _data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog.clone(), long_scheduler())
            .await;
    f.report("with-launch", recovery_launch_declarations(), catalog)
        .await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;

    for _ in 0..3 {
        let at = f.now().await;
        let _ = f.reading_at(PI.1, at, at).await;
    }
    sqlx::query(
        "insert into quota_pair_lifecycle(owner_id,provider,account,mode,origin)
         values($1,'opencode','usage-pi','legacy','fresh')",
    )
    .bind(owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let installed_on = sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
        "select installed_on from _sqlx_migrations where version=215 and success",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let old = installed_on - TimeDelta::seconds(2);
    sqlx::query(
        "update quota_pair_lifecycle set updated_at=$2
          where owner_id=$1 and provider='opencode' and account='usage-pi'",
    )
    .bind(owner)
    .bind(old)
    .execute(&f.pool)
    .await
    .unwrap();
    for (attempt, historical_at) in [
        (1_i64, old - TimeDelta::minutes(10)),
        (2_i64, old - TimeDelta::minutes(5)),
    ] {
        let updated = sqlx::query(
            "update go_usage_snapshots
                set poll_kind=null, activation_epoch=null, confirmation_id=null,
                    source_revision=null, completion_boundary=0,
                    hub_started_at=$3, worker_fetched_at=$3, hub_received_at=$3
              where owner_id=$1 and provider='opencode' and account='usage-pi' and attempt=$2",
        )
        .bind(owner)
        .bind(attempt)
        .bind(historical_at)
        .execute(&f.pool)
        .await
        .unwrap();
        assert_eq!(updated.rows_affected(), 1);
    }
    sqlx::query(
        "insert into go_account_permissions
           (owner_id,provider,account,auto_enabled,delegates_allowed,revision)
         values($1,'opencode','usage-pi',true,true,4)",
    )
    .bind(owner)
    .execute(&f.pool)
    .await
    .unwrap();

    let pwa = pwa_client(&f);
    let before_refusal: Value = sqlx::query_scalar(
        "select jsonb_build_object(
           'lifecycle', (select jsonb_build_object('mode',mode,'origin',origin,'polling',polling_machine_id)
              from quota_pair_lifecycle where owner_id=$1 and account='usage-pi'),
           'snapshots', (select count(*) from go_usage_snapshots where owner_id=$1 and account='usage-pi'),
           'pins', (select count(*) from go_confirmed_source_pins where owner_id=$1 and account='usage-pi'),
           'permissions', (select jsonb_build_object('auto',auto_enabled,'delegates',delegates_allowed,'revision',revision)
              from go_account_permissions where owner_id=$1 and provider='opencode' and account='usage-pi'))",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (status, _) = recovery_confirm(&f, PI.1, machine, "missing-continuity", false).await;
    assert_eq!(status, 422);
    let after_refusal: Value = sqlx::query_scalar(
        "select jsonb_build_object(
           'lifecycle', (select jsonb_build_object('mode',mode,'origin',origin,'polling',polling_machine_id)
              from quota_pair_lifecycle where owner_id=$1 and account='usage-pi'),
           'snapshots', (select count(*) from go_usage_snapshots where owner_id=$1 and account='usage-pi'),
           'pins', (select count(*) from go_confirmed_source_pins where owner_id=$1 and account='usage-pi'),
           'permissions', (select jsonb_build_object('auto',auto_enabled,'delegates',delegates_allowed,'revision',revision)
              from go_account_permissions where owner_id=$1 and provider='opencode' and account='usage-pi'))",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after_refusal, before_refusal);

    let (status, recovered) = recovery_confirm(&f, PI.1, machine, "recovery-owner", true).await;
    assert_eq!(status, 200, "{recovered}");
    let rights: (bool, bool, i64) = sqlx::query_as(
        "select auto_enabled,delegates_allowed,revision
           from go_account_permissions where owner_id=$1 and account='usage-pi'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(rights, (false, false, 5));
    let pin_count: i64 = sqlx::query_scalar(
        "select count(*) from go_confirmed_source_pins where owner_id=$1 and account='usage-pi'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(pin_count, 1);
    let before_named: Value = pwa_pair(&pwa, PI.0).await;
    assert!(
        before_named["live_revision"].is_null(),
        "recovery trial must not enable native pairing before a named measurement: {before_named}"
    );
    assert_eq!(before_named["approved"], false);
    assert_eq!(before_named["delegates_allowed"], false);
    assert_eq!(before_named["owner_auto_allowed"], false);
    assert_eq!(before_named["delegate_auto_allowed"], false);

    let first_at = f.now().await;
    let first_named = f.reading_at(PI.1, first_at, first_at).await;
    assert!(first_named.attempt > 3);
    let pairing = pwa_pair(&pwa, PI.0).await;
    assert!(pairing["live_revision"].is_string(), "{pairing}");
    assert_eq!(pairing["approved"], false);
    assert_eq!(pairing["delegates_allowed"], false);
    assert_eq!(pairing["owner_auto_allowed"], false);
    assert_eq!(pairing["delegate_auto_allowed"], false);

    let pi_selector = selector(&f, PI.0, "pi", PI.1);
    let read = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_native_pair", "go_pair": pi_selector}),
    )
    .await;
    assert_eq!(read["value"]["linked"], false);
    assert_eq!(read["value"]["harness"], "pi");
    assert_eq!(read["value"]["profile"], PI.0);
    assert_eq!(read["value"]["usage_source"], PI.1);
    assert_eq!(read["value"]["delegates_allowed"], false);
    assert_eq!(read["value"]["owner_auto_allowed"], false);
    assert_eq!(read["value"]["delegate_auto_allowed"], false);
    assert_eq!(read["value"]["paid_readiness"], "not_established");
    let proposal = json!({
        "setting": "go_native_pair",
        "go_pair": pi_selector,
        "after": {"action": "confirm"},
        "reason": "synthetic recovered owner link",
        "base_revision": read["revision"],
        "read_proof": read["read_proof"],
        "operation_key": "recovered-pair-confirm-1",
    });
    let response = call_tool(&f, execution, generation, "settings.propose", &proposal).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(pending["status"], "pending_approval");
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(active_approvals(&f, PI.0).await, 0);
    assert_eq!(f.eligible(PI.0).await, Eligibility::Unapproved);

    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(active_approvals(&f, PI.0).await, 0);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    let facts = approval_facts(&f, PI.0).await;
    assert_eq!(facts.state, "active");
    assert_eq!(facts.harness, "pi");
    assert_eq!(facts.profile, PI.0);
    assert_eq!(facts.usage_source, PI.1);
    assert_eq!(facts.owner_auto, None);
    assert_eq!(facts.delegate_auto, None);
    assert_eq!(facts.delegation, None);
    assert_eq!(facts.auto_revision, 0);
    assert_eq!(facts.delegation_revision, 0);
    let bound = pwa_pair(&pwa, PI.0).await;
    assert_eq!(bound["approved"], true);
    assert_eq!(bound["delegates_allowed"], false);
    assert_eq!(bound["owner_auto_allowed"], false);
    assert_eq!(bound["delegate_auto_allowed"], false);
    let rights_after_pair: (bool, bool, i64) = sqlx::query_as(
        "select auto_enabled,delegates_allowed,revision
           from go_account_permissions where owner_id=$1 and account='usage-pi'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(rights_after_pair, (false, false, 5));

    let receipt = match f.eligible(PI.0).await {
        Eligibility::AwaitingFreshPoll(receipt) => receipt,
        other => panic!("pair confirmation must wait for a fresh named measurement: {other:?}"),
    };
    let binding = binding_for_profile(&f, &receipt, PI.0).await;
    let candidate = resolve(
        &f.pool,
        &f.hub,
        f.scope().owner,
        f.scope().machine,
        f.scope().control,
        f.scope().restore,
        PI.0,
    )
    .await
    .expect("live recovered Pi candidate");
    assert!(
        candidate
            .models
            .iter()
            .any(|item| item.model == binding.model),
        "live Pi candidate must advertise the bound paid model: {:?}",
        candidate.models
    );
    assert!(
        !proves(&f, &binding).await,
        "approval alone must not prove paid use before the next measurement"
    );
    let second_at = f.now().await;
    let second_named = f.reading_at(PI.1, second_at, second_at).await;
    assert!(second_named.attempt > first_named.attempt);
    assert_eq!(second_named.attempt, receipt.attempt_floor + 1);
    assert!(matches!(
        f.eligible(PI.0).await,
        Eligibility::Fresh(active) if active.request_id == receipt.request_id
    ));
    assert!(proves(&f, &binding).await);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}
