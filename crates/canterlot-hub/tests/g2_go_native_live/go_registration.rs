//! Явная регистрация новой именованной пары Go через настройки и прямое PWA.
//! Только синтетические данные; настоящие подписки и процессы не затрагиваются.

use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    activity::Thresholds,
    config::{ActivityConfig, LimitsConfig, MemoryConfig, SchedulerConfig, SessionToolsConfig},
    executions,
    http::router,
    machines,
    scheduler::{ClaimedJob, JobKind},
    session_tools::{self, Caller, ToolContext, ToolErrorCode, settle::SettleConfig},
    singleton::Singleton,
    testkit::{self, TestClient},
};
use canterlot_proto::{release::ReleaseGates, worker::v1::worker_data_client::WorkerDataClient};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tonic::{
    Request, Streaming,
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

fn launch_declarations() -> pb::GoDeclarations {
    let (_, profile, revision) = source_pins().into_iter().next().expect("usage-main pin");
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

async fn acquire_manual_scheduler(pool: &PgPool) -> Singleton {
    Singleton::acquire(&pool.connect_options(), "scheduler")
        .await
        .expect("scheduler singleton acquire")
        .expect("scheduler singleton must be free before spawning the test hub")
}

async fn registration_fixture(
    pool: PgPool,
    launches: bool,
) -> (
    Fixture,
    mpsc::Sender<pb::DataUp>,
    Streaming<pb::DataDown>,
    Singleton,
) {
    let scheduler = acquire_manual_scheduler(&pool).await;
    let (mut f, data_tx, data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    if launches {
        f.report("with-launch", launch_declarations(), catalog())
            .await;
    }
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

fn registration_selector(account: &str, machine: Uuid) -> Value {
    json!({
        "kind": "fresh",
        "account": account,
        "polling_machine_id": machine.to_string(),
    })
}

fn read_args(account: &str, machine: Uuid) -> Value {
    json!({
        "setting": "go_registration",
        "go_registration": registration_selector(account, machine),
    })
}

fn proposal_args(account: &str, machine: Uuid, read: &Value, reason: &str, key: &str) -> Value {
    json!({
        "setting": "go_registration",
        "go_registration": registration_selector(account, machine),
        "after": {"action": "register"},
        "reason": reason,
        "base_revision": read["revision"],
        "read_proof": read["read_proof"],
        "operation_key": key,
    })
}

async fn read_ok(f: &Fixture, execution: Uuid, generation: i64, args: Value) -> Value {
    let response = call_tool(f, execution, generation, "settings.read", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    serde_json::from_str(&response.result_json).expect("settings.read json")
}

async fn propose_ok(f: &Fixture, execution: Uuid, generation: i64, args: &Value) -> Value {
    let response = call_tool(f, execution, generation, "settings.propose", args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    serde_json::from_str(&response.result_json).expect("settings.propose json")
}

fn pwa_client(f: &Fixture) -> TestClient {
    TestClient::in_process(router(f.hub.app().clone())).as_owner()
}

async fn direct_preview(f: &Fixture, account: &str, machine: Uuid) -> Value {
    let body = json!({
        "kind": "fresh",
        "account": account,
        "polling_machine_id": machine,
        "legacy_scopes": [],
    });
    let response = pwa_client(f)
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(body),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "direct preview failed: {}",
        String::from_utf8_lossy(&response.body)
    );
    response.json()
}

async fn direct_confirm(f: &Fixture, account: &str, machine: Uuid, key: &str) -> (u16, Value) {
    let preview = direct_preview(f, account, machine).await;
    assert_eq!(preview["status"], "ready", "{preview}");
    let body = json!({
        "preview_id": preview["preview_id"],
        "confirmation_id": preview["confirmation_id"],
        "kind": "fresh",
        "account": account,
        "expected": preview["expected"],
    });
    let response = pwa_client(f)
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some(key),
            Some(body),
        )
        .await;
    let status = response.status.as_u16();
    let value = if status == 200 {
        response.json()
    } else {
        Value::Null
    };
    (status, value)
}

async fn pwa_accounts(f: &Fixture) -> Value {
    let response = pwa_client(f)
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(response.status.as_u16(), 200);
    response.json()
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
    let key = format!("registration-{request}-{behavior}");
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

async fn observe_started_delegated_execution(
    f: &mut Fixture,
    conversation: Uuid,
    execution: Uuid,
    generation: i64,
) {
    let machine = f.scope().machine;
    assert!(
        f.hub
            .registry
            .has_capability(machine, canterlot_hub::session::CAPABILITY_INSTRUCTIONS_V1)
    );
    assert!(
        f.hub
            .registry
            .has_capability(machine, canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1)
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
            .any(|cap| cap == canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1)
    );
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

async fn business_state(f: &Fixture, account: &str) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object(
           'lifecycle_count', (select count(*) from quota_pair_lifecycle
             where owner_id=$1 and provider='opencode' and account=$2),
           'lifecycle', (select jsonb_build_object(
              'mode',mode,'origin',origin,'polling_machine_id',polling_machine_id,
              'confirmation_id',confirmation_id,'converted_at',converted_at,
              'activation_epoch',activation_epoch,'updated_at',updated_at)
             from quota_pair_lifecycle
             where owner_id=$1 and provider='opencode' and account=$2),
           'pins_count', (select count(*) from go_confirmed_source_pins
             where owner_id=$1 and account=$2),
           'pins', (select coalesce(jsonb_agg(jsonb_build_object(
              'machine_id',machine_id,'profile_id',profile_id,
              'binding_revision',binding_revision,'account_revision',account_revision,
              'restore_generation',restore_generation,'confirmation_id',confirmation_id,
              'recovery_trial_id',recovery_trial_id) order by id), '[]'::jsonb)
             from go_confirmed_source_pins where owner_id=$1 and account=$2),
           'edges_count', (select count(*) from go_confirmed_source_edges where owner_id=$1),
           'snapshots', (select coalesce(jsonb_agg(jsonb_build_object(
              'attempt',attempt,'poll_kind',poll_kind,'hub_started_at',hub_started_at,
              'hub_received_at',hub_received_at,'completion_boundary',completion_boundary)
              order by attempt), '[]'::jsonb)
             from go_usage_snapshots where owner_id=$1 and account=$2),
           'poll_state', (select jsonb_build_object(
              'latest_attempt',latest_attempt,'last_success_attempt',last_success_attempt,
              'source_machine_id',source_machine_id,'source_profile_id',source_profile_id,
              'source_binding_revision',source_binding_revision,
              'completion_seq',completion_seq,'updated_at',updated_at)
             from go_usage_poll_state where owner_id=$1 and account=$2),
           'provider_limit', (select to_jsonb(pl) from provider_limits pl
             where provider='opencode' and account=$2),
           'limit_snapshots', (select coalesce(jsonb_agg(jsonb_build_object(
              'window_kind',window_kind,'used_permille',used_permille,
              'observed_at',observed_at,'source',source) order by id), '[]'::jsonb)
             from limit_snapshots where provider='opencode' and account=$2),
           'permissions', (select to_jsonb(g) from go_account_permissions g
             where owner_id=$1 and provider='opencode' and account=$2),
           'native_approvals_count', (select count(*) from go_native_owner_approvals
             where owner_id=$1),
           'explicit_approvals_count', (select count(*) from go_explicit_approvals
             where owner_id=$1),
           'turn_assignments_count', (select count(*) from quota_turn_assignments
             where owner_id=$1),
           'schedules_count', (select count(*) from schedules where owner_id=$1)
         )",
    )
    .bind(f.scope().owner)
    .bind(account)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn registration_outcome(f: &Fixture, account: &str) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object(
           'lifecycle', (select jsonb_build_object(
              'mode',mode,'origin',origin,'polling_machine_id',polling_machine_id,
              'confirmation_present',confirmation_id is not null,
              'converted_present',converted_at is not null,
              'activation_present',activation_epoch is not null)
             from quota_pair_lifecycle
             where owner_id=$1 and provider='opencode' and account=$2),
           'pins', (select jsonb_build_object(
              'count',count(*),'machine_id',min(machine_id::text),
              'profile_id',min(profile_id::text),
              'binding_revision',min(binding_revision::text),
              'account_revision',min(account_revision),
              'restore_generation',min(restore_generation::text),
              'confirmation_present',bool_and(confirmation_id is not null),
              'recovery_trial_present',bool_or(recovery_trial_id is not null))
             from go_confirmed_source_pins where owner_id=$1 and account=$2),
           'edges_count', (select count(*) from go_confirmed_source_edges where owner_id=$1),
           'provider_limit', (select jsonb_build_object(
              'five_hour_used_permille',five_hour_used_permille,
              'weekly_used_permille',weekly_used_permille,
              'monthly_used_permille',monthly_used_permille,
              'data_confidence',data_confidence,
              'five_observed',five_hour_observed_at is not null,
              'weekly_observed',weekly_observed_at is not null,
              'monthly_observed',monthly_observed_at is not null)
             from provider_limits where provider='opencode' and account=$2),
           'limit_snapshots', (select coalesce(jsonb_agg(jsonb_build_object(
              'window',window_kind,'used',used_permille,'source',source)
              order by window_kind), '[]'::jsonb)
             from limit_snapshots where provider='opencode' and account=$2),
           'permissions', (select count(*) from go_account_permissions
             where owner_id=$1 and provider='opencode' and account=$2),
           'native_approvals_count', (select count(*) from go_native_owner_approvals
             where owner_id=$1),
           'explicit_approvals_count', (select count(*) from go_explicit_approvals
             where owner_id=$1),
           'turn_assignments_count', (select count(*) from quota_turn_assignments
             where owner_id=$1),
           'schedules_count', (select count(*) from schedules where owner_id=$1)
         )",
    )
    .bind(f.scope().owner)
    .bind(account)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

fn private_markers(f: &Fixture, direct: &Value, extra: &[String]) -> Vec<String> {
    let scope = f.scope();
    let mut markers = vec![
        scope.owner.to_string(),
        scope.control.to_string(),
        scope.restore.to_string(),
        f.machine.token.clone(),
    ];
    for key in ["preview_id", "confirmation_id"] {
        if let Some(value) = direct[key].as_str() {
            markers.push(value.to_owned());
        }
    }
    if let Some(expected) = direct["expected"].as_object() {
        for key in ["source_profile_id", "source_binding_revision"] {
            if let Some(value) = expected.get(key).and_then(Value::as_str) {
                markers.push(value.to_owned());
            }
        }
    }
    for entry in catalog().entries {
        markers.push(entry.native_profile_id);
        markers.push(entry.native_revision);
    }
    for (_, profile, revision) in source_pins() {
        markers.push(profile.to_string());
        markers.push(revision.to_string());
    }
    markers.extend(extra.iter().cloned());
    markers
}

fn assert_no_markers(text: &str, markers: &[String]) {
    for marker in markers {
        assert!(
            !text.contains(marker),
            "private marker leaked: {marker} in {text}"
        );
    }
}

#[tokio::test]
async fn go_registration_fresh_settings_matches_direct_pwa_and_applies_only_after_owner_allow() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = registration_fixture(pool, true).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;

    let direct = direct_preview(&f, "usage-main", machine).await;
    assert_eq!(direct["status"], "ready", "{direct}");
    let before = business_state(&f, "usage-main").await;
    let read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    assert_eq!(read["setting"], "go_registration");
    assert_eq!(read["value"]["action"], "register");
    assert_eq!(read["value"]["kind"], "fresh");
    assert_eq!(read["value"]["registered"], false);
    assert_eq!(read["value"]["account"], "usage-main");
    assert_eq!(read["value"]["machine_id"], json!(machine.to_string()));
    assert_eq!(read["value"]["status"], "ready");
    assert_eq!(read["value"]["blockers"], json!([]));
    assert_eq!(
        read["value"]["next_steps"],
        json!([
            "owner_confirm_registration",
            "fresh_named_measurement_before_paid_use"
        ])
    );
    assert_eq!(
        read["value"]["unknowns"],
        json!(["paid_readiness_not_established"])
    );
    assert_eq!(
        read["value"]["affected"],
        json!({
            "conversations": "unchanged",
            "routes": "unchanged",
            "pending_work": "unchanged",
            "schedules": "unchanged"
        })
    );
    assert_eq!(read["value"]["effect"]["registration"], "not_registered");
    assert_eq!(read["value"]["effect"]["auto"], "unchanged");
    assert_eq!(read["value"]["effect"]["delegates"], "unchanged");
    assert_eq!(read["value"]["effect"]["native_approval"], "unchanged");
    assert_eq!(read["value"]["effect"]["paid_readiness"], "not_established");
    assert_eq!(read["value_complete"], true);
    assert!(
        read["read_proof"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert!(
        read["revision"]
            .as_i64()
            .is_some_and(|value| (0..=9_007_199_254_740_991).contains(&value))
    );
    assert!(serde_json::to_vec(&read).unwrap().len() <= 32 * 1024);
    let mut markers = private_markers(&f, &direct, &[]);
    assert_no_markers(&read.to_string(), &markers);
    assert_eq!(business_state(&f, "usage-main").await, before);

    let args = proposal_args(
        "usage-main",
        machine,
        &read,
        "synthetic fresh registration",
        "registration-key-1",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(pending["status"], "pending_approval");
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(business_state(&f, "usage-main").await, before);
    let confirm_id: String = sqlx::query_scalar(
        "select basis->>'confirmation_id' from settings_proposal_bases where request_id=$1",
    )
    .bind(request)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    markers.push(confirm_id.clone());
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(payload["setting"], "go_registration");
    assert_eq!(payload["before"], read["value"]);
    assert_eq!(payload["before"]["saved_polling_machine_id"], Value::Null);
    assert_eq!(
        payload["before"]["effect"]["transition_reading"],
        "not_published"
    );
    assert_eq!(payload["before"]["effect"]["limit_alarms"], "not_evaluated");
    assert_eq!(payload["after"]["registered"], true);
    assert_eq!(payload["after"]["lifecycle"], "named");
    assert_eq!(
        payload["after"]["saved_polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(
        payload["after"]["effect"]["registration"],
        "registered_named_fresh_pair"
    );
    assert_eq!(
        payload["after"]["effect"]["transition_reading"],
        "published"
    );
    assert_eq!(payload["after"]["effect"]["limit_alarms"], "may_evaluate");
    assert_eq!(
        payload["after"]["effect"]["paid_readiness"],
        "not_established"
    );
    assert_eq!(payload["after"]["paid_readiness"], "not_established");
    assert_eq!(payload["after"]["effect"]["delegates"], "unchanged");
    assert_no_markers(&payload.to_string(), &markers);
    let event_text: String = sqlx::query_scalar(
        "select payload::text from events
          where kind='request_opened' and conversation_id=$1
          order by scope_seq desc limit 1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_no_markers(&event_text, &markers);

    let replay = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(replay["request_id"], pending["request_id"]);
    assert_eq!(replay["status"], "pending_approval");
    let conflict_args = proposal_args(
        "usage-main",
        machine,
        &read,
        "different intent",
        "registration-key-1",
    );
    let conflict = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &conflict_args,
    )
    .await;
    assert_eq!(conflict.error_code, "invalid_arguments");
    assert!(conflict.error_message.contains("operation_key_conflict"));
    let request_count: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(request_count, 1);
    assert_eq!(business_state(&f, "usage-main").await, before);

    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(business_state(&f, "usage-main").await, before);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    let outcome = registration_outcome(&f, "usage-main").await;
    assert_eq!(outcome["lifecycle"]["mode"], "named");
    assert_eq!(outcome["lifecycle"]["origin"], "fresh");
    assert_eq!(
        outcome["lifecycle"]["polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(outcome["lifecycle"]["confirmation_present"], true);
    assert_eq!(outcome["lifecycle"]["activation_present"], true);
    assert_eq!(outcome["pins"]["count"], 1);
    assert_eq!(outcome["pins"]["confirmation_present"], true);
    assert_eq!(outcome["pins"]["recovery_trial_present"], false);
    assert_eq!(outcome["provider_limit"]["data_confidence"], "exact");
    assert_eq!(outcome["provider_limit"]["five_hour_used_permille"], 50);
    assert_eq!(outcome["provider_limit"]["weekly_used_permille"], 250);
    assert_eq!(outcome["provider_limit"]["monthly_used_permille"], 550);
    assert_eq!(
        outcome["limit_snapshots"],
        json!([
            {"window": "five_hour", "used": 50, "source": "poll"},
            {"window": "monthly", "used": 550, "source": "poll"},
            {"window": "weekly", "used": 250, "source": "poll"}
        ])
    );
    assert_eq!(outcome["native_approvals_count"], 0);
    assert_eq!(outcome["explicit_approvals_count"], 0);
    assert_eq!(outcome["turn_assignments_count"], 0);
    assert_eq!(outcome["schedules_count"], 0);
    let job_payloads: String = sqlx::query_scalar(
        "select coalesce(string_agg(payload::text, ' '), '') from scheduled_jobs
          where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_no_markers(&job_payloads, &markers);
    let view = pwa_accounts(&f).await;
    let account = view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "usage-main")
        .expect("registered account in PWA view");
    assert_eq!(account["lifecycle"]["mode"], "named");
    assert_eq!(account["lifecycle"]["origin"], "fresh");

    let applied_state = business_state(&f, "usage-main").await;
    let replay_after = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(replay_after["state"], "decision_applied");
    assert_eq!(replay_after["replayed"], true);
    assert_eq!(business_state(&f, "usage-main").await, applied_state);
    let request_count_after: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(request_count_after, 1);
    let post_read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    assert_eq!(post_read["value"]["registered"], true);
    assert_eq!(post_read["value"]["lifecycle"], "named");
    assert_eq!(
        post_read["value"]["saved_polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(
        post_read["value"]["effect"]["registration"],
        "registered_named_pair"
    );
    assert_eq!(
        post_read["value"]["effect"]["transition_reading"],
        "unknown"
    );
    assert_eq!(post_read["value"]["effect"]["limit_alarms"], "unknown");
    assert_eq!(
        post_read["value"]["effect"]["paid_readiness"],
        "not_established"
    );
    assert!(
        !post_read
            .to_string()
            .contains("registered_named_fresh_pair")
    );
    assert!(!post_read.to_string().contains("may_evaluate"));
    assert!(!post_read.to_string().contains("\"published\""));
    assert!(
        post_read["value"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "already_named"),
        "{post_read}"
    );
    assert_eq!(post_read["value_complete"], false);
    assert!(post_read["read_proof"].is_null());
    assert_no_markers(&post_read.to_string(), &markers);
    assert_eq!(business_state(&f, "usage-main").await, applied_state);

    let pool2 = testkit::db().await;
    let (f2, _data_tx2, _data_down2, mut scheduler2) = registration_fixture(pool2, true).await;
    let now2 = f2.now().await;
    let _ = f2.reading_at("usage-main", now2, now2).await;
    let (status, _) = direct_confirm(&f2, "usage-main", f2.scope().machine, "direct-fresh-1").await;
    assert_eq!(status, 200);
    let direct_outcome = registration_outcome(&f2, "usage-main").await;
    assert_eq!(
        outcome["lifecycle"]["polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(outcome["pins"]["machine_id"], json!(machine.to_string()));
    assert_eq!(
        outcome["pins"]["restore_generation"],
        json!(f.scope().restore.to_string())
    );
    let other_machine = f2.scope().machine;
    assert_eq!(
        direct_outcome["lifecycle"]["polling_machine_id"],
        json!(other_machine.to_string())
    );
    assert_eq!(
        direct_outcome["pins"]["machine_id"],
        json!(other_machine.to_string())
    );
    assert_eq!(
        direct_outcome["pins"]["restore_generation"],
        json!(f2.scope().restore.to_string())
    );
    let mut normalized_outcome = outcome;
    let mut normalized_direct = direct_outcome;
    normalized_outcome["lifecycle"]["polling_machine_id"] = json!("<owner-machine>");
    normalized_outcome["pins"]["machine_id"] = json!("<owner-machine>");
    normalized_outcome["pins"]["restore_generation"] = json!("<installation-restore>");
    normalized_direct["lifecycle"]["polling_machine_id"] = json!("<owner-machine>");
    normalized_direct["pins"]["machine_id"] = json!("<owner-machine>");
    normalized_direct["pins"]["restore_generation"] = json!("<installation-restore>");
    assert_eq!(normalized_direct, normalized_outcome);
    assert!(scheduler.still_held().await);
    assert!(scheduler2.still_held().await);
    scheduler.release().await;
    scheduler2.release().await;
}

#[tokio::test]
async fn go_registration_denial_is_idempotent_and_distinct_key_opens_new_card() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = registration_fixture(pool, true).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    let before = business_state(&f, "usage-main").await;
    let read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    let args = proposal_args(
        "usage-main",
        machine,
        &read,
        "synthetic fresh registration",
        "registration-denial-key",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let key = format!("registration-deny-{request}");
    assert_eq!(
        decide_with_key(&f, conversation, request, "deny", &key).await,
        200
    );
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(business_state(&f, "usage-main").await, before);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "declined");
    assert_eq!(business_state(&f, "usage-main").await, before);
    assert_eq!(
        decide_with_key(&f, conversation, request, "deny", &key).await,
        200
    );
    assert_eq!(request_state(&f, request).await, "declined");
    let requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests, 1);
    let fresh_read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    let distinct = proposal_args(
        "usage-main",
        machine,
        &fresh_read,
        "another synthetic registration",
        "registration-distinct-key",
    );
    let second = propose_ok(&f, execution, generation, &distinct).await;
    let second_request = Uuid::parse_str(second["request_id"].as_str().unwrap()).unwrap();
    assert_ne!(second_request, request);
    assert_eq!(second["status"], "pending_approval");
    assert_eq!(business_state(&f, "usage-main").await, before);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_registration_rejects_forged_inputs_missing_context_and_roles() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, mut scheduler) = registration_fixture(pool, true).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    let before = business_state(&f, "usage-main").await;
    let read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    let valid_propose = proposal_args(
        "usage-main",
        machine,
        &read,
        "synthetic fresh registration",
        "registration-forged",
    );
    let requests_before: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();

    for forged in [
        json!({"setting": "go_registration"}),
        json!({"go_registration": registration_selector("usage-main", machine)}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main"
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "account": "usage-main", "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "conversion", "account": "usage-main",
            "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "recovery", "account": "usage-main",
            "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "Bad Account",
            "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": Uuid::nil().to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": Uuid::now_v7().to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": machine.to_string(), "legacy_scopes": []
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": machine.to_string(),
            "confirmation_id": Uuid::now_v7().to_string()
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": machine.to_string(), "preview_id": "private"
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": machine.to_string(), "expected": {}
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": machine.to_string(), "same_subscription": true
        }}),
        json!({"setting": "go_registration", "go_registration": {
            "kind": "fresh", "account": "usage-main",
            "polling_machine_id": machine.to_string(), "proof": "opaque"
        }}),
        json!({"setting": "hibernate", "go_registration": registration_selector("usage-main", machine)}),
        json!({"setting": "go_profiles", "go_registration": registration_selector("usage-main", machine)}),
        json!({"setting": "go_native_pair", "go_registration": registration_selector("usage-main", machine)}),
        json!({"setting": "go_conversion", "go_registration": registration_selector("usage-main", machine)}),
        {
            let mut value = read_args("usage-main", machine);
            value["go_account"] = json!("usage-main");
            value
        },
        {
            let mut value = read_args("usage-main", machine);
            value["go_pair"] = json!({"machine_id": machine.to_string(), "harness": "opencode",
                "profile": MAIN.0, "usage_source": MAIN.1});
            value
        },
        {
            let mut value = read_args("usage-main", machine);
            value["go_action"] = json!("grant");
            value
        },
        {
            let mut value = read_args("usage-main", machine);
            value["go_conversion"] = json!({"kind": "fresh", "account": "usage-main",
                "polling_machine_id": machine.to_string()});
            value
        },
        {
            let mut value = read_args("usage-main", machine);
            value["limit"] = json!(1);
            value
        },
        {
            let mut value = read_args("usage-main", machine);
            value["cursor"] = json!("opaque");
            value
        },
        {
            let mut value = read_args("usage-main", machine);
            value["go_registration"]["extra"] = json!("secret");
            value
        },
    ] {
        let response = call_tool(&f, execution, generation, "settings.read", &forged).await;
        assert_eq!(response.error_code, "invalid_arguments", "{forged}");
        assert!(!response.error_message.contains("usage-main"));
    }

    let malformed_after = [
        json!(null),
        json!({}),
        json!({"action": "confirm"}),
        json!({"action": "register", "extra": true}),
        json!({"action": "register", "confirmation_id": Uuid::now_v7().to_string()}),
        json!({"action": "register", "expected": {}}),
        json!({"action": "grant"}),
    ];
    for after in malformed_after {
        let mut value = valid_propose.clone();
        value["after"] = after;
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments", "{value}");
    }
    for (field, bad) in [
        ("confirmation_id", json!(Uuid::now_v7().to_string())),
        ("preview_id", json!("private-preview")),
        ("expected", json!({})),
        ("same_subscription", json!(true)),
        ("legacy_scopes", json!([])),
        (
            "go_conversion",
            json!({"kind": "fresh", "account": "usage-main",
            "polling_machine_id": machine.to_string()}),
        ),
        ("go_action", json!("grant")),
        ("read_proof", Value::Null),
        ("base_revision", json!(999999)),
    ] {
        let mut value = valid_propose.clone();
        value[field] = bad;
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments", "{value}");
    }
    {
        let mut value = valid_propose.clone();
        value["setting"] = json!("hibernate");
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments");
    }
    {
        let mut value = valid_propose.clone();
        value["go_pair"] = json!({"machine_id": machine.to_string(), "harness": "opencode",
            "profile": MAIN.0, "usage_source": MAIN.1});
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments");
    }
    {
        let mut value = valid_propose.clone();
        value["go_registration"]["kind"] = json!("conversion");
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments");
    }

    let context = generic_context(&f);
    let caller = generic_caller(&f, conversation, execution);
    let error = session_tools::call(
        &context,
        &caller,
        "settings.read",
        read_args("usage-main", machine),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::CapabilityMissing);
    let error = session_tools::call(&context, &caller, "settings.propose", valid_propose.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::CapabilityMissing);

    let foreign = testkit::seed(&f.pool).await;
    let foreign_machine = foreign.machine_id;
    let foreign_owner = foreign.owner_id;
    let forged_selector = read_args("usage-main", foreign_machine);
    let response = call_tool(&f, execution, generation, "settings.read", &forged_selector).await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(!response.error_message.contains(&foreign_owner.to_string()));
    let mut forged_propose = valid_propose.clone();
    forged_propose["go_registration"]["polling_machine_id"] = json!(foreign_machine.to_string());
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &forged_propose,
    )
    .await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(!response.error_message.contains(&foreign_owner.to_string()));

    let (delegate_conversation, delegate_execution, delegate_generation) =
        reader(&f, owner, "ask", Some(conversation)).await;
    observe_started_delegated_execution(
        &mut f,
        delegate_conversation,
        delegate_execution,
        delegate_generation,
    )
    .await;
    let denied = call_tool(
        &f,
        delegate_execution,
        delegate_generation,
        "settings.read",
        &read_args("usage-main", machine),
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");
    assert!(!denied.error_message.contains("usage-main"));
    let denied = call_tool(
        &f,
        delegate_execution,
        delegate_generation,
        "settings.propose",
        &valid_propose,
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");
    assert!(!denied.error_message.contains("usage-main"));

    let (_, read_only_execution, read_only_generation) = reader(&f, owner, "read_only", None).await;
    let denied = call_tool(
        &f,
        read_only_execution,
        read_only_generation,
        "settings.read",
        &read_args("usage-main", machine),
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");
    assert!(!denied.error_message.contains("usage-main"));
    let denied = call_tool(
        &f,
        read_only_execution,
        read_only_generation,
        "settings.propose",
        &valid_propose,
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");

    let requests_after: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests_after, requests_before);
    assert_eq!(business_state(&f, "usage-main").await, before);

    sqlx::query("update installation set restore_generation=$1")
        .bind(Uuid::now_v7())
        .execute(&f.pool)
        .await
        .unwrap();
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &read_args("usage-main", machine),
    )
    .await;
    assert_eq!(response.error_code, "capability_missing");
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &valid_propose,
    )
    .await;
    assert_eq!(response.error_code, "capability_missing");
    assert_eq!(business_state(&f, "usage-main").await, before);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_registration_managed_launch_and_native_only_use_separate_authorities() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    f.report("with-launch", launch_declarations(), catalog())
        .await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    let before = business_state(&f, "usage-main").await;
    let managed = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    assert_eq!(managed["value"]["status"], "ready");
    assert_eq!(managed["value_complete"], true);
    assert!(
        managed["read_proof"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            "usage-main",
            machine,
            &managed,
            "managed launch registration without native catalog",
            "managed-native-off",
        ),
    )
    .await;
    assert_eq!(pending["status"], "pending_approval");
    assert_eq!(business_state(&f, "usage-main").await, before);

    let now2 = f.now().await;
    let _ = f.reading_at("usage-pi", now2, now2).await;
    let native_only_response = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &read_args("usage-pi", machine),
    )
    .await;
    assert_eq!(
        native_only_response.error_code, "",
        "{}",
        native_only_response.error_message
    );
    let native_only: Value = serde_json::from_str(&native_only_response.result_json).unwrap();
    assert_eq!(native_only["value_complete"], false);
    assert!(native_only["read_proof"].is_null());
    assert_ne!(native_only["value"]["status"], "ready");
    assert!(
        native_only["value"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "catalog_missing"),
        "{native_only}"
    );
    let native_propose = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &proposal_args(
            "usage-pi",
            machine,
            &native_only,
            "native-only registration blocked",
            "native-only-off",
        ),
    )
    .await;
    assert_eq!(native_propose.error_code, "invalid_arguments");
    assert!(
        native_propose
            .error_message
            .contains("go_registration_not_ready")
    );
    assert_eq!(business_state(&f, "usage-pi").await["lifecycle_count"], 0);
}

async fn delayed_stale_case(
    launches: bool,
    account: &str,
    mutate: impl AsyncFnOnce(&mut Fixture) -> String,
) -> (String, Value) {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, mut scheduler) = registration_fixture(pool, launches).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at(account, now, now).await;
    let before = business_state(&f, account).await;
    let read = read_ok(&f, execution, generation, read_args(account, machine)).await;
    assert_eq!(read["value"]["status"], "ready", "{read}");
    let args = proposal_args(
        account,
        machine,
        &read,
        "synthetic delayed registration",
        "registration-delayed-key",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    let note = mutate(&mut f).await;
    let after_mutation = business_state(&f, account).await;
    run_settings_change_job(&f, conversation, request).await;
    let state = request_state(&f, request).await;
    assert_eq!(state, "setting_changed");
    assert_eq!(business_state(&f, account).await, after_mutation);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
    (note, before)
}

#[tokio::test]
async fn go_registration_delayed_stale_evidence_restore_access_and_catalog_do_not_mutate() {
    let (_, _) = delayed_stale_case(true, "usage-main", async |f: &mut Fixture| {
        let changed = sqlx::query(
            "update go_usage_snapshots
                set hub_started_at=hub_started_at - interval '10 minutes'
              where owner_id=$1 and account='usage-main'",
        )
        .bind(f.scope().owner)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(changed, 1);
        "snapshot".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(true, "usage-main", async |f: &mut Fixture| {
        sqlx::query("update installation set restore_generation=$1")
            .bind(Uuid::now_v7())
            .execute(&f.pool)
            .await
            .unwrap();
        "restore".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(true, "usage-main", async |f: &mut Fixture| {
        sqlx::query("update conversations set permission_mode='read_only' where owner_id=$1")
            .bind(f.scope().owner)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("update conversations set permission_mode='ask' where owner_id=$1")
            .bind(f.scope().owner)
            .execute(&f.pool)
            .await
            .unwrap();
        "access".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(false, "usage-pi", async |f: &mut Fixture| {
        publish(
            &f.hub,
            &f.machine,
            &mut f.peer,
            report("lost-catalog", Some(declarations()), None),
        )
        .await;
        "catalog".to_owned()
    })
    .await;

    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = registration_fixture(pool, true).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    let before = business_state(&f, "usage-main").await;
    let read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    let args = proposal_args(
        "usage-main",
        machine,
        &read,
        "decision direct-poll gate",
        "registration-direct-gate",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let mut app = f.hub.app().clone();
    app.release = ReleaseGates::tests_with_go_native_execution();
    let restricted = TestClient::in_process(router(app)).as_owner();
    let response = restricted
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/requests/{request}/decision"),
            Some("registration-gate-denied"),
            Some(json!({"kind": "permission", "behavior": "allow", "message": null})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let rejection: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(rejection.as_deref(), Some("setting_changed"));
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(business_state(&f, "usage-main").await, before);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_registration_deadline_during_write_rolls_back_and_replays_terminal() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = registration_fixture(pool, true).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    let before = business_state(&f, "usage-main").await;
    let read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    let args = proposal_args(
        "usage-main",
        machine,
        &read,
        "synthetic deadline registration",
        "registration-deadline-key",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(business_state(&f, "usage-main").await, before);

    sqlx::query("create sequence go_registration_deadline_hits")
        .execute(&f.pool)
        .await
        .unwrap();
    let before_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_registration_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(before_sequence, (1, false));
    let probe = format!(
        "create or replace function go_registration_deadline_probe() returns trigger
          language plpgsql as $probe$
         begin
           perform nextval('go_registration_deadline_hits');
           update requests
              set expires_at = clock_timestamp() - interval '1 second'
            where id = '{request}'::uuid;
           return NEW;
         end
         $probe$",
    );
    sqlx::query(sqlx::AssertSqlSafe(probe))
        .execute(&f.pool)
        .await
        .unwrap();
    let trigger = format!(
        "create trigger go_registration_deadline_trigger
           before insert on quota_pair_lifecycle
           for each row
           when (NEW.owner_id = '{}'::uuid and NEW.account = 'usage-main')
           execute function go_registration_deadline_probe()",
        owner
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger))
        .execute(&f.pool)
        .await
        .unwrap();

    run_settings_change_job(&f, conversation, request).await;
    let after_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_registration_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(after_sequence, (1, true));
    assert_eq!(request_state(&f, request).await, "expired");
    assert_eq!(business_state(&f, "usage-main").await, before);
    let outcome = registration_outcome(&f, "usage-main").await;
    assert!(outcome["lifecycle"].is_null());

    let replay = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(replay["state"], "expired");
    assert_eq!(replay["replayed"], true);
    let sequence_after_replay: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_registration_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(sequence_after_replay, after_sequence);
    assert_eq!(business_state(&f, "usage-main").await, before);
    let request_count: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(request_count, 1);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_registration_already_converted_named_pair_is_reported_neutrally() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = registration_fixture(pool, true).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    let saved_machine = machines::add(&f.pool, owner, "synthetic-converted")
        .await
        .unwrap();
    let confirmation = Uuid::now_v7();
    let inserted = sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
            polling_machine_id)
         values($1,'opencode','usage-main','named','converted',clock_timestamp(),$2,$3)",
    )
    .bind(owner)
    .bind(confirmation)
    .bind(saved_machine.machine_id)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(inserted.rows_affected(), 1);
    let before = business_state(&f, "usage-main").await;
    let direct = direct_preview(&f, "usage-main", machine).await;
    assert_eq!(direct["status"], "conflicted", "{direct}");
    assert!(
        direct["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["code"] == "already_named"),
        "{direct}"
    );
    let read = read_ok(&f, execution, generation, read_args("usage-main", machine)).await;
    assert_eq!(read["value"]["registered"], true);
    assert_eq!(read["value"]["lifecycle"], "named");
    assert_eq!(
        read["value"]["saved_polling_machine_id"],
        json!(saved_machine.machine_id.to_string())
    );
    assert_eq!(read["value"]["machine_id"], json!(machine.to_string()));
    assert_eq!(
        read["value"]["effect"]["registration"],
        "registered_named_pair"
    );
    assert_eq!(read["value"]["effect"]["transition_reading"], "unknown");
    assert_eq!(read["value"]["effect"]["limit_alarms"], "unknown");
    assert_eq!(read["value"]["effect"]["paid_readiness"], "not_established");
    assert!(!read.to_string().contains("registered_named_fresh_pair"));
    assert!(!read.to_string().contains("may_evaluate"));
    assert!(!read.to_string().contains("\"published\""));
    assert!(
        read["value"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "already_named"),
        "{read}"
    );
    assert_eq!(read["value_complete"], false);
    assert!(read["read_proof"].is_null());
    let markers = private_markers(&f, &direct, &[confirmation.to_string()]);
    assert_no_markers(&read.to_string(), &markers);
    assert_eq!(business_state(&f, "usage-main").await, before);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}
