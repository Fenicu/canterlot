//! Явный перевод прежнего входа Go через карточку настроек и прямое PWA.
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

const ACCOUNT: &str = "usage-main";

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
        account: ACCOUNT.into(),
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

async fn legacy_conversion_fixture(
    pool: PgPool,
) -> (
    Fixture,
    mpsc::Sender<pb::DataUp>,
    Streaming<pb::DataDown>,
    Singleton,
) {
    let scheduler = acquire_manual_scheduler(&pool).await;
    let (mut f, data_tx, data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    f.report("with-launch", launch_declarations(), catalog())
        .await;
    (f, data_tx, data_down, scheduler)
}

async fn reader(f: &Fixture, owner: Uuid, mode: &str, parent: Option<Uuid>) -> (Uuid, Uuid, i64) {
    let conversation = testkit::seed_conversation(&f.pool, owner, f.machine.machine_id).await;
    sqlx::query(
        "update conversations set permission_mode=$2, parent_conversation_id=$3,
            spawn_depth=case when $3::uuid is null then 0 else 1 end,
            harness='claude_code', workdir='/tmp/project', memory_domain='work',
            title='private-conversation-title'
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

fn legacy_selector(account: &str, machine: Uuid) -> Value {
    json!({
        "kind": "conversion",
        "account": account,
        "polling_machine_id": machine.to_string(),
    })
}

fn read_args(account: &str, machine: Uuid) -> Value {
    json!({
        "setting": "go_legacy_conversion",
        "go_legacy_conversion": legacy_selector(account, machine),
    })
}

fn proposal_args(account: &str, machine: Uuid, read: &Value, reason: &str, key: &str) -> Value {
    json!({
        "setting": "go_legacy_conversion",
        "go_legacy_conversion": legacy_selector(account, machine),
        "after": {"action": "convert"},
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

async fn direct_preview_conversion(f: &Fixture, account: &str, machine: Uuid) -> Value {
    let body = json!({
        "kind": "conversion",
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

async fn direct_confirm_conversion(
    f: &Fixture,
    account: &str,
    machine: Uuid,
    key: &str,
) -> (u16, Value) {
    let preview = direct_preview_conversion(f, account, machine).await;
    assert_eq!(preview["status"], "ready", "{preview}");
    let body = json!({
        "preview_id": preview["preview_id"],
        "confirmation_id": preview["confirmation_id"],
        "kind": "conversion",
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
    let key = format!("legacy-conversion-{request}-{behavior}");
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

struct LegacySetup {
    chat: Uuid,
    schedule_enabled: Uuid,
    schedule_disabled: Uuid,
    rule_machine: Uuid,
    rule_harness: String,
    rule_group: String,
}

async fn setup_legacy_conversion(f: &Fixture, account: &str, now: DateTime<Utc>) -> LegacySetup {
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    assert_eq!(
        sqlx::query(
            "insert into quota_pair_lifecycle(owner_id,provider,account,mode,origin)
             values($1,'opencode',$2,'legacy','converted')",
        )
        .bind(owner)
        .bind(account)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,account)
             values($1,'opencode','opencode','OpenCode',$2)
             on conflict (machine_id,harness) do update set
               provider=excluded.provider,title=excluded.title,account=excluded.account",
        )
        .bind(machine)
        .bind(account)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let _ = f.reading_at(account, now, now).await;
    let chat = testkit::seed_conversation(&f.pool, owner, machine).await;
    assert_eq!(
        sqlx::query(
            "update conversations set harness='opencode', model=$2,
                    title='private-chat-title', workdir='/tmp/private-work',
                    memory_domain='work'
              where id=$1",
        )
        .bind(chat)
        .bind(MODEL)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let schedule_enabled = Uuid::now_v7();
    let schedule_disabled = Uuid::now_v7();
    for (id, name, enabled, cron) in [
        (
            schedule_enabled,
            "private-enabled-schedule",
            true,
            "0 9 * * *",
        ),
        (
            schedule_disabled,
            "private-disabled-schedule",
            false,
            "0 10 * * *",
        ),
    ] {
        assert_eq!(
            sqlx::query(
                "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,
                                        next_fire_at,memory_domain)
                 values($1,$2,$3,$4,$5,'UTC',
                        jsonb_build_object('kind','existing_session',
                                           'conversation_id',$6::uuid::text),
                        'private schedule prompt', $7, 'work')",
            )
            .bind(id)
            .bind(owner)
            .bind(name)
            .bind(enabled)
            .bind(cron)
            .bind(chat)
            .bind(now + chrono::TimeDelta::days(1))
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
            1
        );
    }
    assert_eq!(
        sqlx::query(
            "insert into quota_binding_overrides
               (owner_id,machine_id,harness,group_kind,provider_group,target_kind,
                target_subscription,target_account,revision)
             values($1,$2,'opencode','prefix','opencode-go','pair','opencode',$3,1)",
        )
        .bind(owner)
        .bind(machine)
        .bind(account)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        sqlx::query(
            "insert into free_tier_exhaustions
               (machine_id,harness,provider,model,resets_at,observed_at,account)
             values($1,'opencode','opencode','opencode/deepseek-v4.1-flash',$2,$3,'')",
        )
        .bind(machine)
        .bind(now + chrono::TimeDelta::hours(1))
        .bind(now)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    LegacySetup {
        chat,
        schedule_enabled,
        schedule_disabled,
        rule_machine: machine,
        rule_harness: "opencode".into(),
        rule_group: "opencode-go".into(),
    }
}

async fn conversion_state(f: &Fixture, account: &str) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object(
           'lifecycle', (select to_jsonb(x) from (
              select mode,origin,polling_machine_id,converted_at,confirmation_id,
                     activation_epoch,updated_at
                from quota_pair_lifecycle
               where owner_id=$1 and provider='opencode' and account=$2) x),
           'scopes', (select coalesce(jsonb_agg(jsonb_build_object(
              'machine_id',machine_id,'harness',harness) order by machine_id,harness),'[]'::jsonb)
              from quota_pair_legacy_scopes
              where owner_id=$1 and provider='opencode' and account=$2),
           'free_tier', (select coalesce(jsonb_agg(jsonb_build_object(
              'machine_id',machine_id,'harness',harness,'provider',provider,
              'model',model,'account',account,'resets_at',resets_at,'observed_at',observed_at)
              order by machine_id,harness,provider,model,account),'[]'::jsonb)
              from free_tier_exhaustions
              where machine_id in (select id from machines where owner_id=$1)),
           'schedules', (select coalesce(jsonb_agg(jsonb_build_object(
              'id',id,'enabled',enabled,'revision',revision,
              'visible_revision',visible_revision) order by id),'[]'::jsonb)
              from schedules where owner_id=$1),
           'schedule_events', (select count(*) from events where kind='schedule_changed'),
           'provider_limit', (select to_jsonb(pl) from provider_limits pl
              where provider='opencode' and account=$2),
           'limit_snapshots', (select count(*) from limit_snapshots
              where provider='opencode' and account=$2),
           'pair_invalidated', (select count(*) from events
              where kind='limits_pair_invalidated' and payload->>'account'=$2),
           'permissions', (select to_jsonb(g) from go_account_permissions g
              where owner_id=$1 and provider='opencode' and account=$2),
           'native_approvals', (select count(*) from go_native_owner_approvals
              where owner_id=$1),
           'explicit_approvals', (select count(*) from go_explicit_approvals
              where owner_id=$1),
           'turn_assignments', (select count(*) from quota_turn_assignments
              where owner_id=$1),
           'chat_bindings', (select count(*) from go_chat_bindings where owner_id=$1),
           'schedule_runs', (select count(*) from schedule_runs where owner_id=$1)
         )",
    )
    .bind(f.scope().owner)
    .bind(account)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn request_count(f: &Fixture) -> i64 {
    sqlx::query_scalar("select count(*) from requests where kind='settings_change'")
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn outcome_shape(f: &Fixture, account: &str, setup: &LegacySetup, machine: Uuid) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object(
           'lifecycle_mode', (select mode from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2),
           'lifecycle_origin', (select origin from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2),
           'polling_machine_ok', (select polling_machine_id=$3 from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2),
           'confirmation_present', (select confirmation_id is not null from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2),
           'converted_present', (select converted_at is not null from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2),
           'activation_present', (select activation_epoch is not null from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2),
           'scopes', (select coalesce(jsonb_agg(jsonb_build_object(
              'owner_machine',machine_id=$3,'harness',harness) order by harness),'[]'::jsonb)
              from quota_pair_legacy_scopes
              where owner_id=$1 and provider='opencode' and account=$2),
           'free_tier', (select coalesce(jsonb_agg(jsonb_build_object(
              'account',account,'harness',harness,'provider',provider,'model',model)
              order by account,harness,provider,model),'[]'::jsonb)
              from free_tier_exhaustions where machine_id=$3),
           'free_tier_legacy_matches_named', (select exists(
              select 1 from free_tier_exhaustions l
                join free_tier_exhaustions n
                  on n.machine_id=l.machine_id and n.harness=l.harness
                 and n.provider=l.provider and n.model=l.model and n.account=$2
               where l.machine_id=$3 and l.account=''
                 and l.resets_at=n.resets_at and l.observed_at=n.observed_at)),
           'schedules', (select coalesce(jsonb_agg(jsonb_build_object(
              'role', case when id=$4 then 'enabled'
                           when id=$5 then 'disabled' else 'other' end,
              'enabled',enabled,'revision',revision,
              'visible_revision',visible_revision)
              order by case when id=$4 then 0 else 1 end),'[]'::jsonb)
              from schedules where owner_id=$1),
           'schedule_events', (select count(*) from events where kind='schedule_changed'),
           'pair_invalidated', (select count(*) from events
              where kind='limits_pair_invalidated' and payload->>'account'=$2),
           'provider_limit', (select jsonb_build_object(
              'data_confidence',data_confidence,
              'five_hour',five_hour_used_permille,
              'weekly',weekly_used_permille,
              'monthly',monthly_used_permille)
              from provider_limits where provider='opencode' and account=$2),
           'limit_snapshots', (select coalesce(jsonb_agg(jsonb_build_object(
              'window_kind',window_kind,'used_permille',used_permille,'source',source,
              'machine_ok',machine_id=$3,'execution_null',execution_id is null)
              order by window_kind),'[]'::jsonb)
              from limit_snapshots where provider='opencode' and account=$2),
           'permissions', (select count(*) from go_account_permissions
              where owner_id=$1 and provider='opencode' and account=$2),
           'native_approvals', (select count(*) from go_native_owner_approvals
              where owner_id=$1),
           'explicit_approvals', (select count(*) from go_explicit_approvals
              where owner_id=$1),
           'turn_assignments', (select count(*) from quota_turn_assignments
              where owner_id=$1)
         )",
    )
    .bind(f.scope().owner)
    .bind(account)
    .bind(machine)
    .bind(setup.schedule_enabled)
    .bind(setup.schedule_disabled)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn schedule_row(f: &Fixture, schedule: Uuid) -> (bool, i64, i64) {
    sqlx::query_as("select enabled,revision,visible_revision from schedules where id=$1")
        .bind(schedule)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn schedule_event_count(f: &Fixture, schedule: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from events
          where kind='schedule_changed' and payload->>'id'=$1",
    )
    .bind(schedule.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

fn private_markers(f: &Fixture, direct: &Value, setup: &LegacySetup) -> Vec<String> {
    let scope = f.scope();
    let mut markers = vec![
        scope.owner.to_string(),
        scope.control.to_string(),
        scope.restore.to_string(),
        f.machine.token.clone(),
        "private-chat-title".to_owned(),
        "private-enabled-schedule".to_owned(),
        "private-disabled-schedule".to_owned(),
        "private schedule prompt".to_owned(),
        "/tmp/private-work".to_owned(),
        "/tmp/project".to_owned(),
        "private-conversation-title".to_owned(),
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
    let _ = setup;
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
async fn go_legacy_conversion_settings_matches_direct_pwa_and_applies_only_after_owner_allow() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    assert_eq!(before["limit_snapshots"], 0);

    let direct = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(direct["status"], "ready", "{direct}");
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(read["setting"], "go_legacy_conversion");
    assert_eq!(read["actions"], json!(["read", "propose"]));
    assert_eq!(read["value"]["action"], "convert");
    assert_eq!(read["value"]["kind"], "conversion");
    assert_eq!(read["value"]["account"], ACCOUNT);
    assert_eq!(read["value"]["machine_id"], json!(machine.to_string()));
    assert_eq!(read["value"]["converted"], false);
    assert_eq!(read["value"]["lifecycle"], "legacy");
    assert_eq!(read["value"]["saved_polling_machine_id"], Value::Null);
    assert_eq!(read["value"]["proposed_lifecycle"], "named");
    assert_eq!(
        read["value"]["proposed_polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(read["value"]["status"], "ready");
    assert_eq!(read["value"]["blockers"], json!([]));
    assert_eq!(read["value"]["pending_work"], "not_detected");
    assert_eq!(read["value"]["work_blockers"], json!([]));
    assert_eq!(read["value_complete"], true);
    assert!(
        read["revision"]
            .as_i64()
            .is_some_and(|value| (0..=9_007_199_254_740_991).contains(&value))
    );
    assert!(
        read["read_proof"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert_eq!(read["saved"], read["value"]);
    assert_eq!(read["effective"], read["value"]);
    assert_eq!(read["value"]["affected"]["complete"], true);
    assert_eq!(read["value"]["legacy_scopes"].as_array().unwrap().len(), 1);
    assert_eq!(
        read["value"]["legacy_scopes"][0]["harness"],
        json!("opencode")
    );
    assert_eq!(
        read["value"]["legacy_scopes"][0]["machine_id"],
        json!(machine.to_string())
    );
    let chats = read["value"]["affected"]["chats"].as_array().unwrap();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0]["conversation_id"], json!(setup.chat.to_string()));
    assert_eq!(chats[0]["machine_id"], json!(machine.to_string()));
    assert_eq!(chats[0]["harness"], json!("opencode"));
    assert!(chats[0].get("title").is_none());
    assert!(chats[0].get("model").is_none());
    let rules = read["value"]["affected"]["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["machine_id"], json!(machine.to_string()));
    assert_eq!(rules[0]["harness"], json!("opencode"));
    assert_eq!(rules[0]["group_kind"], json!("prefix"));
    assert_eq!(rules[0]["provider_group"], json!("opencode-go"));
    assert_eq!(rules[0]["target_kind"], json!("pair"));
    assert!(rules[0].get("revision").is_none());
    let schedules = read["value"]["affected"]["schedules"].as_array().unwrap();
    assert_eq!(schedules.len(), 2);
    let enabled_row = schedules
        .iter()
        .find(|row| row["schedule_id"] == json!(setup.schedule_enabled.to_string()))
        .expect("enabled schedule");
    let disabled_row = schedules
        .iter()
        .find(|row| row["schedule_id"] == json!(setup.schedule_disabled.to_string()))
        .expect("disabled schedule");
    assert_eq!(enabled_row["enabled"], true);
    assert_eq!(enabled_row["will_suspend"], true);
    assert_eq!(disabled_row["enabled"], false);
    assert_eq!(disabled_row["will_suspend"], false);
    assert!(enabled_row.get("name").is_none());
    assert!(enabled_row.get("revision").is_none());
    assert_eq!(read["value"]["carry_over"]["free_blocks"]["total"], 1);
    assert_eq!(
        read["value"]["carry_over"]["free_blocks"]["by_scope"][0]["machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(
        read["value"]["carry_over"]["free_blocks"]["by_scope"][0]["harness"],
        json!("opencode")
    );
    assert_eq!(
        read["value"]["carry_over"]["free_blocks"]["by_scope"][0]["count"],
        1
    );
    assert_eq!(
        read["value"]["effect"]["conversion"],
        json!("not_converted")
    );
    assert_eq!(
        read["value"]["effect"]["transition_reading"],
        json!("not_published")
    );
    assert_eq!(
        read["value"]["effect"]["limit_alarms"],
        json!("not_evaluated")
    );
    assert_eq!(read["value"]["proposed"]["applied"], false);
    assert_eq!(read["value"]["proposed"]["lifecycle"], "named");
    assert_eq!(
        read["value"]["proposed"]["polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(read["value"]["proposed"]["origin"], "converted");
    assert_eq!(read["value"]["proposed"]["effect"], "convert_legacy_pair");
    assert_eq!(read["value"]["proposed"]["transition_reading"], "published");
    assert_eq!(read["value"]["proposed"]["limit_alarms"], "may_evaluate");
    assert_eq!(
        read["value"]["proposed"]["schedules_suspended"],
        json!([setup.schedule_enabled.to_string()])
    );
    assert_eq!(read["value"]["paid_readiness"], "not_established");
    assert_eq!(
        read["value"]["proposed"]["paid_readiness"],
        "not_established"
    );
    assert_eq!(read["value"]["unchanged"]["conversations"], true);
    assert_eq!(read["value"]["unchanged"]["routes"], true);
    assert_eq!(read["value"]["unchanged"]["queued_work"], true);
    assert_eq!(
        read["value"]["unchanged"]["authorizations"]["owner_auto"],
        "unchanged"
    );
    assert_eq!(
        read["value"]["unchanged"]["authorizations"]["delegate_access"],
        "unchanged"
    );
    assert_eq!(
        read["value"]["unchanged"]["authorizations"]["native_approval"],
        "unchanged"
    );
    for not_performed in [
        "recovery",
        "legacy_poller_shutdown",
        "measurement_start",
        "native_pair_grant",
        "auto_or_delegate_grant",
        "subscription_continuity_confirmation",
        "paid_readiness",
    ] {
        assert!(
            read["value"]["not_performed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == not_performed),
            "missing not_performed {not_performed}: {read}"
        );
    }
    assert_eq!(read["value"]["incomplete"], json!([]));
    assert!(
        serde_json::to_vec(&read).unwrap().len() <= 32 * 1024,
        "read response must stay bounded"
    );
    // Безопасный публичный паритет с прямым предпросмотром PWA.
    assert_eq!(read["value"]["status"], direct["status"]);
    assert_eq!(
        read["value"]["legacy_scopes"][0]["machine_id"],
        direct["required_legacy_scopes"][0]["machine_id"]
    );
    assert_eq!(
        read["value"]["affected"]["chats"][0]["conversation_id"],
        direct["affected"]["chats"][0]["conversation_id"]
    );
    assert_eq!(
        read["value"]["affected"]["schedules"][0]["schedule_id"],
        direct["affected"]["schedules"][0]["schedule_id"]
    );
    let markers = private_markers(&f, &direct, &setup);
    assert_no_markers(&read.to_string(), &markers);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);

    let args = proposal_args(
        ACCOUNT,
        machine,
        &read,
        "synthetic legacy conversion",
        "legacy-conversion-key-1",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(pending["status"], "pending_approval");
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(request_count(&f).await, 1);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let confirm_id: String = sqlx::query_scalar(
        "select basis->>'confirmation_id' from settings_proposal_bases where request_id=$1",
    )
    .bind(request)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut payload_markers = markers.clone();
    payload_markers.push(confirm_id.clone());
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(payload["setting"], "go_legacy_conversion");
    assert_eq!(payload["before"], read["value"]);
    assert_eq!(payload["after"]["converted"], true);
    assert_eq!(payload["after"]["lifecycle"], "named");
    assert_eq!(
        payload["after"]["saved_polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(
        payload["after"]["effect"]["conversion"],
        "converted_named_pair"
    );
    assert_eq!(
        payload["after"]["effect"]["transition_reading"],
        "published"
    );
    assert_eq!(payload["after"]["effect"]["limit_alarms"], "may_evaluate");
    assert_eq!(payload["after"]["proposed"]["applied"], true);
    assert_eq!(
        payload["after"]["next_steps"],
        json!(["fresh_named_measurement_before_paid_use"])
    );
    assert_eq!(payload["after"]["paid_readiness"], "not_established");
    assert_no_markers(&payload.to_string(), &payload_markers);
    let event_text: String = sqlx::query_scalar(
        "select payload::text from events
          where kind='request_opened' and conversation_id=$1
          order by scope_seq desc limit 1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_no_markers(&event_text, &payload_markers);

    let replay = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(replay["request_id"], pending["request_id"]);
    assert_eq!(replay["status"], "pending_approval");
    let conflict_args = proposal_args(
        ACCOUNT,
        machine,
        &read,
        "different intent",
        "legacy-conversion-key-1",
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
    assert_eq!(request_count(&f).await, 1);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);

    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    let before_apply = conversion_state(&f, ACCOUNT).await;
    assert_eq!(before_apply, before);
    assert_eq!(before_apply["limit_snapshots"], 0);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    let shape = outcome_shape(&f, ACCOUNT, &setup, machine).await;
    assert_eq!(shape["lifecycle_mode"], "named");
    assert_eq!(shape["lifecycle_origin"], "converted");
    assert_eq!(shape["polling_machine_ok"], true);
    assert_eq!(shape["confirmation_present"], true);
    assert_eq!(shape["converted_present"], true);
    assert_eq!(shape["activation_present"], true);
    assert_eq!(
        shape["scopes"],
        json!([{"owner_machine": true, "harness": "opencode"}])
    );
    assert_eq!(shape["free_tier_legacy_matches_named"], true);
    assert_eq!(
        shape["free_tier"],
        json!([
            {"account": "", "harness": "opencode", "provider": "opencode",
             "model": "opencode/deepseek-v4.1-flash"},
            {"account": "usage-main", "harness": "opencode", "provider": "opencode",
             "model": "opencode/deepseek-v4.1-flash"}
        ])
    );
    assert_eq!(
        shape["schedules"],
        json!([
            {"role": "enabled", "enabled": false, "revision": 2, "visible_revision": 2},
            {"role": "disabled", "enabled": false, "revision": 1, "visible_revision": 1}
        ])
    );
    assert_eq!(shape["schedule_events"], 1);
    assert_eq!(shape["pair_invalidated"], 1);
    assert_eq!(shape["provider_limit"]["data_confidence"], "exact");
    assert_eq!(shape["provider_limit"]["five_hour"], 50);
    assert_eq!(shape["provider_limit"]["weekly"], 250);
    assert_eq!(shape["provider_limit"]["monthly"], 550);
    assert_eq!(
        shape["limit_snapshots"],
        json!([
            {
                "window_kind": "five_hour",
                "used_permille": 50,
                "source": "poll",
                "machine_ok": true,
                "execution_null": true
            },
            {
                "window_kind": "monthly",
                "used_permille": 550,
                "source": "poll",
                "machine_ok": true,
                "execution_null": true
            },
            {
                "window_kind": "weekly",
                "used_permille": 250,
                "source": "poll",
                "machine_ok": true,
                "execution_null": true
            }
        ])
    );
    assert_eq!(shape["limit_snapshots"].as_array().unwrap().len(), 3);
    assert_eq!(shape["permissions"], 0);
    assert_eq!(shape["native_approvals"], 0);
    assert_eq!(shape["explicit_approvals"], 0);
    assert_eq!(shape["turn_assignments"], 0);
    let (enabled_now, enabled_rev, enabled_visible) =
        schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled_now, enabled_rev, enabled_visible), (false, 2, 2));
    assert_eq!(schedule_event_count(&f, setup.schedule_enabled).await, 1);
    let (disabled_now, disabled_rev, disabled_visible) =
        schedule_row(&f, setup.schedule_disabled).await;
    assert_eq!(
        (disabled_now, disabled_rev, disabled_visible),
        (false, 1, 1)
    );
    assert_eq!(schedule_event_count(&f, setup.schedule_disabled).await, 0);
    let rule: (String, Option<String>, i64) = sqlx::query_as(
        "select target_kind,target_account,revision from quota_binding_overrides
          where owner_id=$1 and machine_id=$2 and harness=$3 and group_kind='prefix'
            and provider_group=$4",
    )
    .bind(owner)
    .bind(setup.rule_machine)
    .bind(&setup.rule_harness)
    .bind(&setup.rule_group)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(rule, ("pair".into(), Some(ACCOUNT.into()), 1));

    let applied_state = conversion_state(&f, ACCOUNT).await;
    assert_eq!(applied_state["limit_snapshots"], 3);
    let replay_after = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(replay_after["state"], "decision_applied");
    assert_eq!(replay_after["replayed"], true);
    assert_eq!(conversion_state(&f, ACCOUNT).await, applied_state);
    assert_eq!(request_count(&f).await, 1);
    let post_read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(post_read["value"]["converted"], true);
    assert_eq!(post_read["value"]["lifecycle"], "named");
    assert_eq!(
        post_read["value"]["saved_polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(post_read["value"]["status"], "conflicted");
    assert!(
        post_read["value"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "already_named"),
        "{post_read}"
    );
    assert_eq!(post_read["value_complete"], false);
    assert_eq!(post_read["actions"], json!(["read"]));
    assert!(post_read["read_proof"].is_null());
    assert!(!post_read.to_string().contains("convert_legacy_pair"));
    assert!(!post_read.to_string().contains("\"published\""));
    assert!(!post_read.to_string().contains("may_evaluate"));
    assert_no_markers(&post_read.to_string(), &payload_markers);
    assert_eq!(conversion_state(&f, ACCOUNT).await, applied_state);

    let pool2 = testkit::db().await;
    let (f2, _data_tx2, _data_down2, mut scheduler2) = legacy_conversion_fixture(pool2).await;
    let now2 = f2.now().await;
    let setup2 = setup_legacy_conversion(&f2, ACCOUNT, now2).await;
    let before2 = conversion_state(&f2, ACCOUNT).await;
    assert_eq!(before2["limit_snapshots"], 0);
    let (status, _) = direct_confirm_conversion(
        &f2,
        ACCOUNT,
        f2.scope().machine,
        "direct-legacy-conversion-1",
    )
    .await;
    assert_eq!(status, 200);
    let direct_shape = outcome_shape(&f2, ACCOUNT, &setup2, f2.scope().machine).await;
    assert_eq!(direct_shape, shape);
    assert!(scheduler.still_held().await);
    assert!(scheduler2.still_held().await);
    scheduler.release().await;
    scheduler2.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_already_fresh_named_pair_is_not_a_legacy_conversion() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let saved_machine = machines::add(&f.pool, owner, "synthetic-fresh-saved")
        .await
        .unwrap();
    let confirmation = Uuid::now_v7();
    assert_eq!(
        sqlx::query(
            "update quota_pair_lifecycle
                set mode='named', origin='fresh', converted_at=clock_timestamp(),
                    confirmation_id=$2, polling_machine_id=$3, updated_at=clock_timestamp()
              where owner_id=$1 and provider='opencode' and account=$4",
        )
        .bind(owner)
        .bind(confirmation)
        .bind(saved_machine.machine_id)
        .bind(ACCOUNT)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let direct = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(direct["status"], "conflicted", "{direct}");
    let mut markers = private_markers(&f, &direct, &setup);
    markers.push(confirmation.to_string());
    let before = conversion_state(&f, ACCOUNT).await;
    let requests_before = request_count(&f).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(read["value_complete"], false);
    assert_eq!(read["actions"], json!(["read"]));
    assert!(read["read_proof"].is_null());
    assert_eq!(read["value"]["status"], "conflicted");
    assert!(
        read["value"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "already_named"),
        "{read}"
    );
    assert_eq!(read["value"]["lifecycle"], "named");
    assert_eq!(read["value"]["converted"], false);
    assert_eq!(
        read["value"]["saved_polling_machine_id"],
        json!(saved_machine.machine_id.to_string())
    );
    assert_eq!(read["value"]["machine_id"], json!(machine.to_string()));
    assert_eq!(read["value"]["proposed_lifecycle"], "named");
    assert_eq!(
        read["value"]["proposed_polling_machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(read["value"]["proposed"]["applied"], false);
    assert_eq!(read["value"]["proposed"]["effect"], "already_named");
    assert_eq!(
        read["value"]["effect"]["conversion"],
        "registered_named_pair"
    );
    assert_eq!(read["value"]["effect"]["transition_reading"], "unknown");
    assert_eq!(read["value"]["effect"]["limit_alarms"], "unknown");
    assert_eq!(read["value"]["proposed"]["transition_reading"], "unknown");
    assert_eq!(read["value"]["proposed"]["limit_alarms"], "unknown");
    let text = read.to_string();
    for forbidden in [
        "converted_named_pair",
        "convert_legacy_pair",
        "\"published\"",
        "may_evaluate",
    ] {
        assert!(!text.contains(forbidden), "{forbidden}: {text}");
    }
    assert_no_markers(&text, &markers);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let refused = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "fresh named is not conversion",
            "legacy-conversion-fresh-named-key",
        ),
    )
    .await;
    assert_eq!(refused.error_code, "invalid_arguments");
    assert_eq!(request_count(&f).await, requests_before);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);

    let hidden_ids = add_hidden_rows(&f, &setup, now, 1, "fresh").await;
    let before_incomplete = conversion_state(&f, ACCOUNT).await;
    let incomplete = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(incomplete["value_complete"], false);
    assert_eq!(incomplete["actions"], json!(["read"]));
    assert!(incomplete["read_proof"].is_null());
    assert_eq!(incomplete["value"]["lifecycle"], "named");
    assert_eq!(incomplete["value"]["converted"], false);
    assert_eq!(
        incomplete["value"]["saved_polling_machine_id"],
        json!(saved_machine.machine_id.to_string())
    );
    assert_eq!(
        incomplete["value"]["machine_id"],
        json!(machine.to_string())
    );
    assert_eq!(incomplete["value"]["proposed"]["applied"], false);
    assert_eq!(incomplete["value"]["proposed"]["effect"], "already_named");
    assert_eq!(
        incomplete["value"]["effect"]["conversion"],
        "registered_named_pair"
    );
    assert_eq!(
        incomplete["value"]["effect"]["transition_reading"],
        "unknown"
    );
    assert_eq!(incomplete["value"]["effect"]["limit_alarms"], "unknown");
    assert_eq!(
        incomplete["value"]["proposed"]["transition_reading"],
        "unknown"
    );
    assert_eq!(incomplete["value"]["proposed"]["limit_alarms"], "unknown");
    assert_eq!(
        incomplete["value"]["incomplete"],
        json!(["hidden_rule"]),
        "{incomplete}"
    );
    let incomplete_text = incomplete.to_string();
    assert!(!incomplete_text.contains("hidden..fresh-0"));
    for hidden_id in hidden_ids {
        assert!(!incomplete_text.contains(&hidden_id.to_string()));
    }
    for forbidden in [
        "converted_named_pair",
        "convert_legacy_pair",
        "\"published\"",
        "may_evaluate",
    ] {
        assert!(
            !incomplete_text.contains(forbidden),
            "{forbidden}: {incomplete_text}"
        );
    }
    assert_no_markers(&incomplete_text, &markers);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before_incomplete);
    assert_eq!(request_count(&f).await, requests_before);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_schedule_dependency_handles_missing_ids_and_generations() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let chat_a = seed.conversation_id;
    let chat_b = Uuid::now_v7();
    let machine_a = seed.machine_id;
    let machine_b = Uuid::now_v7();
    let expect = |entries: &[(&str, Uuid, i64)]| schedule_dependency_expected(owner, entries);

    assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());
    for target in [
        json!({"kind": "existing_session"}),
        json!({"kind": "existing_session", "conversation_id": null}),
        json!({"kind": "existing_session", "conversation_id": ""}),
        json!({"kind": "existing_session", "conversation_id": "not-a-uuid"}),
        json!({"kind": "existing_session", "conversation_id": 42}),
        json!({"kind": "session_report"}),
        json!({"kind": "session_report", "conversation_id": null}),
        json!({"kind": "session_report", "conversation_id": ""}),
        json!({"kind": "session_report", "conversation_id": "not-a-uuid"}),
        json!({"kind": "new_session"}),
        json!({"kind": "new_session", "machine_id": null}),
        json!({"kind": "new_session", "machine_id": ""}),
        json!({"kind": "new_session", "machine_id": "not-a-uuid"}),
        json!({"kind": "new_session", "machine_id": 42}),
        json!({"kind": "other", "conversation_id": chat_a}),
    ] {
        let schedule = insert_synthetic_schedule(&pool, owner, target).await;
        assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());
        delete_synthetic_schedule(&pool, schedule).await;
        assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());
    }

    let schedule = insert_synthetic_schedule(
        &pool,
        owner,
        json!({"kind": "existing_session", "conversation_id": chat_a.to_string().to_uppercase()}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat_a, 1)])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "session_report", "conversation_id": chat_a.to_string()}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat_a, 2)])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "new_session", "machine_id": machine_a.to_string()}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat_a, 3), ("machine", machine_a, 1)])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "existing_session", "conversation_id": chat_b}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 3),
            ("chat", chat_b, 1),
            ("machine", machine_a, 2),
        ])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "new_session", "machine_id": machine_b}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 3),
            ("chat", chat_b, 2),
            ("machine", machine_a, 2),
            ("machine", machine_b, 1),
        ])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "existing_session", "conversation_id": chat_a}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 4),
            ("chat", chat_b, 2),
            ("machine", machine_a, 2),
            ("machine", machine_b, 2),
        ])
    );
    sqlx::query("update schedules set target=target where id=$1")
        .bind(schedule)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update schedules set name='renamed' where id=$1")
        .bind(schedule)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 4),
            ("chat", chat_b, 2),
            ("machine", machine_a, 2),
            ("machine", machine_b, 2),
        ])
    );
    delete_synthetic_schedule(&pool, schedule).await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 5),
            ("chat", chat_b, 2),
            ("machine", machine_a, 2),
            ("machine", machine_b, 2),
        ])
    );

    let schedule = insert_synthetic_schedule(
        &pool,
        owner,
        json!({"kind": "session_report", "conversation_id": null}),
    )
    .await;
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "session_report", "conversation_id": chat_b}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 5),
            ("chat", chat_b, 3),
            ("machine", machine_a, 2),
            ("machine", machine_b, 2),
        ])
    );
    update_synthetic_schedule_target(&pool, schedule, json!({"kind": "session_report"})).await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 5),
            ("chat", chat_b, 4),
            ("machine", machine_a, 2),
            ("machine", machine_b, 2),
        ])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "new_session", "machine_id": machine_a}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 5),
            ("chat", chat_b, 4),
            ("machine", machine_a, 3),
            ("machine", machine_b, 2),
        ])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "new_session", "machine_id": ""}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 5),
            ("chat", chat_b, 4),
            ("machine", machine_a, 4),
            ("machine", machine_b, 2),
        ])
    );
    update_synthetic_schedule_target(
        &pool,
        schedule,
        json!({"kind": "new_session", "machine_id": machine_a}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 5),
            ("chat", chat_b, 4),
            ("machine", machine_a, 5),
            ("machine", machine_b, 2),
        ])
    );
    delete_synthetic_schedule(&pool, schedule).await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 5),
            ("chat", chat_b, 4),
            ("machine", machine_a, 6),
            ("machine", machine_b, 2),
        ])
    );

    let schedule = insert_synthetic_schedule(
        &pool,
        owner,
        json!({"kind": "session_report", "conversation_id": chat_a}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 6),
            ("chat", chat_b, 4),
            ("machine", machine_a, 6),
            ("machine", machine_b, 2),
        ])
    );
    delete_synthetic_schedule(&pool, schedule).await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 7),
            ("chat", chat_b, 4),
            ("machine", machine_a, 6),
            ("machine", machine_b, 2),
        ])
    );

    let schedule = insert_synthetic_schedule(
        &pool,
        owner,
        json!({"kind": "new_session", "machine_id": machine_b}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 7),
            ("chat", chat_b, 4),
            ("machine", machine_a, 6),
            ("machine", machine_b, 3),
        ])
    );
    delete_synthetic_schedule(&pool, schedule).await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[
            ("chat", chat_a, 7),
            ("chat", chat_b, 4),
            ("machine", machine_a, 6),
            ("machine", machine_b, 4),
        ])
    );
}

#[tokio::test]
async fn go_legacy_conversion_schedule_dependency_ignores_numeric_ids() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let chat = Uuid::parse_str("12345678901234567890123456789012").unwrap();
    let machine = Uuid::parse_str("21098765432109876543210987654321").unwrap();
    let expect = |entries: &[(&str, Uuid, i64)]| schedule_dependency_expected(owner, entries);
    assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());

    let numeric_chat = Uuid::now_v7();
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at)
         values($1,$2,'s','0 9 * * *','UTC',
                jsonb_build_object('kind','existing_session','conversation_id',
                                   12345678901234567890123456789012),
                'p',now())",
    )
    .bind(numeric_chat)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());
    delete_synthetic_schedule(&pool, numeric_chat).await;
    assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());

    let numeric_machine = Uuid::now_v7();
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at)
         values($1,$2,'s','0 9 * * *','UTC',
                jsonb_build_object('kind','new_session','machine_id',
                                   21098765432109876543210987654321),
                'p',now())",
    )
    .bind(numeric_machine)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());
    delete_synthetic_schedule(&pool, numeric_machine).await;
    assert_eq!(schedule_dependency_rows(&pool, owner).await, Vec::new());

    let schedule = insert_synthetic_schedule(
        &pool,
        owner,
        json!({"kind": "existing_session", "conversation_id": "12345678901234567890123456789012"}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat, 1)])
    );
    assert_eq!(
        sqlx::query(
            "update schedules
                set target=jsonb_build_object('kind','existing_session','conversation_id',
                                              12345678901234567890123456789012)
              where id=$1",
        )
        .bind(schedule)
        .execute(&pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat, 2)])
    );
    delete_synthetic_schedule(&pool, schedule).await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat, 2)])
    );

    let schedule = insert_synthetic_schedule(
        &pool,
        owner,
        json!({"kind": "new_session", "machine_id": "21098765432109876543210987654321"}),
    )
    .await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat, 2), ("machine", machine, 1)])
    );
    assert_eq!(
        sqlx::query(
            "update schedules
                set target=jsonb_build_object('kind','new_session','machine_id',
                                              21098765432109876543210987654321)
              where id=$1",
        )
        .bind(schedule)
        .execute(&pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat, 2), ("machine", machine, 2)])
    );
    delete_synthetic_schedule(&pool, schedule).await;
    assert_eq!(
        schedule_dependency_rows(&pool, owner).await,
        expect(&[("chat", chat, 2), ("machine", machine, 2)])
    );
}

#[tokio::test]
async fn go_legacy_conversion_denial_is_idempotent_and_distinct_key_opens_new_card() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let args = proposal_args(
        ACCOUNT,
        machine,
        &read,
        "synthetic legacy conversion denial",
        "legacy-conversion-denial-key",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let key = format!("legacy-conversion-deny-{request}");
    assert_eq!(
        decide_with_key(&f, conversation, request, "deny", &key).await,
        200
    );
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "declined");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    assert_eq!(
        decide_with_key(&f, conversation, request, "deny", &key).await,
        200
    );
    assert_eq!(request_state(&f, request).await, "declined");
    assert_eq!(request_count(&f).await, 1);
    let fresh = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert!(
        fresh["read_proof"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    let distinct = proposal_args(
        ACCOUNT,
        machine,
        &fresh,
        "another synthetic legacy conversion",
        "legacy-conversion-distinct-key",
    );
    let second = propose_ok(&f, execution, generation, &distinct).await;
    let second_request = Uuid::parse_str(second["request_id"].as_str().unwrap()).unwrap();
    assert_ne!(second_request, request);
    assert_eq!(second["status"], "pending_approval");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_rejects_forged_inputs_mixing_roles_and_trust() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let valid_propose = proposal_args(
        ACCOUNT,
        machine,
        &read,
        "synthetic legacy conversion",
        "legacy-conversion-forged",
    );
    let requests_before = request_count(&f).await;
    let catalog_response = call_tool(&f, execution, generation, "settings.read", &json!({})).await;
    assert_eq!(
        catalog_response.error_code, "",
        "{}",
        catalog_response.error_message
    );
    let catalog: Value = serde_json::from_str(&catalog_response.result_json).unwrap();
    let catalog_len = serde_json::to_vec(&catalog).unwrap().len();
    assert!(
        catalog_len <= 8192,
        "root catalog is {catalog_len} bytes, limit is 8192"
    );
    let reference = catalog["references"]
        .as_array()
        .expect("catalog references")
        .iter()
        .find(|item| item["id"] == "go_legacy_conversion")
        .expect("go_legacy_conversion catalog reference");
    assert_eq!(reference["actions"], json!(["read", "propose"]));
    assert_eq!(reference["read_rpc"], "settings.read");
    assert_eq!(reference["propose_rpc"], "settings.propose");

    for forged in [
        json!({"setting": "go_legacy_conversion"}),
        json!({"go_legacy_conversion": legacy_selector(ACCOUNT, machine)}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "account": ACCOUNT, "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "fresh", "account": ACCOUNT, "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "recovery", "account": ACCOUNT, "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": "Bad Account",
            "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": Uuid::nil().to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": Uuid::now_v7().to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": machine.to_string(), "legacy_scopes": []
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": machine.to_string(),
            "confirmation_id": Uuid::now_v7().to_string()
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": machine.to_string(), "preview_id": "private"
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": machine.to_string(), "expected": {}
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": machine.to_string(), "same_subscription": true
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": machine.to_string(), "proof": "opaque"
        }}),
        json!({"setting": "go_legacy_conversion", "go_legacy_conversion": {
            "kind": "conversion", "account": ACCOUNT,
            "polling_machine_id": machine.to_string(), "extra": "secret"
        }}),
        json!({"setting": "hibernate", "go_legacy_conversion": legacy_selector(ACCOUNT, machine)}),
        json!({"setting": "go_profiles", "go_legacy_conversion": legacy_selector(ACCOUNT, machine)}),
        json!({"setting": "go_native_pair", "go_legacy_conversion": legacy_selector(ACCOUNT, machine)}),
        json!({"setting": "go_conversion", "go_legacy_conversion": legacy_selector(ACCOUNT, machine)}),
        json!({"setting": "go_registration", "go_legacy_conversion": legacy_selector(ACCOUNT, machine)}),
        {
            let mut value = read_args(ACCOUNT, machine);
            value["go_conversion"] = legacy_selector(ACCOUNT, machine);
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["go_registration"] = json!({
                "kind": "fresh", "account": ACCOUNT,
                "polling_machine_id": machine.to_string()
            });
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["go_account"] = json!(ACCOUNT);
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["go_pair"] = json!({"machine_id": machine.to_string(), "harness": "opencode",
                "profile": MAIN.0, "usage_source": MAIN.1});
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["go_action"] = json!("grant");
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["snippet_id"] = json!(Uuid::now_v7().to_string());
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["schedule_id"] = json!(Uuid::now_v7().to_string());
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["limit"] = json!(1);
            value
        },
        {
            let mut value = read_args(ACCOUNT, machine);
            value["cursor"] = json!("opaque");
            value
        },
    ] {
        let response = call_tool(&f, execution, generation, "settings.read", &forged).await;
        assert_eq!(response.error_code, "invalid_arguments", "{forged}");
        assert!(!response.error_message.contains(ACCOUNT));
    }

    let malformed_after = [
        json!(null),
        json!({}),
        json!({"action": "confirm"}),
        json!({"action": "convert", "extra": true}),
        json!({"action": "convert", "confirmation_id": Uuid::now_v7().to_string()}),
        json!({"action": "convert", "expected": {}}),
        json!({"action": "convert", "same_subscription": true}),
        json!({"action": "register"}),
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
        ("proof", json!("opaque")),
        ("go_conversion", legacy_selector(ACCOUNT, machine)),
        (
            "go_registration",
            json!({"kind": "fresh", "account": ACCOUNT,
                   "polling_machine_id": machine.to_string()}),
        ),
        (
            "go_pair",
            json!({"machine_id": machine.to_string(), "harness": "opencode",
                   "profile": MAIN.0, "usage_source": MAIN.1}),
        ),
        ("go_action", json!("grant")),
        ("go_account", json!(ACCOUNT)),
        ("snippet_id", json!(Uuid::now_v7().to_string())),
        ("schedule_id", json!(Uuid::now_v7().to_string())),
        ("read_proof", Value::Null),
        ("base_revision", json!(999999)),
    ] {
        let mut value = valid_propose.clone();
        value[field] = bad;
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments", "{value}");
    }
    for wrong_setting in [
        "hibernate",
        "go_profiles",
        "go_native_pair",
        "go_conversion",
        "go_registration",
    ] {
        let mut value = valid_propose.clone();
        value["setting"] = json!(wrong_setting);
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments", "{value}");
    }
    for kind in ["fresh", "recovery", "copy"] {
        let mut value = valid_propose.clone();
        value["go_legacy_conversion"]["kind"] = json!(kind);
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments", "{value}");
    }
    {
        let mut value = valid_propose.clone();
        value["go_legacy_conversion"]["legacy_scopes"] = json!([]);
        let response = call_tool(&f, execution, generation, "settings.propose", &value).await;
        assert_eq!(response.error_code, "invalid_arguments", "{value}");
    }

    let context = generic_context(&f);
    let caller = generic_caller(&f, conversation, execution);
    let error = session_tools::call(
        &context,
        &caller,
        "settings.read",
        read_args(ACCOUNT, machine),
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
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &read_args(ACCOUNT, foreign_machine),
    )
    .await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(!response.error_message.contains(&foreign_owner.to_string()));
    assert!(!response.error_message.contains(ACCOUNT));
    let mut forged_propose = valid_propose.clone();
    forged_propose["go_legacy_conversion"]["polling_machine_id"] =
        json!(foreign_machine.to_string());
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
        &read_args(ACCOUNT, machine),
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");
    assert!(!denied.error_message.contains(ACCOUNT));
    let denied = call_tool(
        &f,
        delegate_execution,
        delegate_generation,
        "settings.propose",
        &valid_propose,
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");
    assert!(!denied.error_message.contains(ACCOUNT));

    let (_, read_only_execution, read_only_generation) = reader(&f, owner, "read_only", None).await;
    let denied = call_tool(
        &f,
        read_only_execution,
        read_only_generation,
        "settings.read",
        &read_args(ACCOUNT, machine),
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");
    assert!(!denied.error_message.contains(ACCOUNT));
    let denied = call_tool(
        &f,
        read_only_execution,
        read_only_generation,
        "settings.propose",
        &valid_propose,
    )
    .await;
    assert_eq!(denied.error_code, "read_only_session");

    assert_eq!(request_count(&f).await, requests_before);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);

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
        &read_args(ACCOUNT, machine),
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
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let _ = setup;
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_hides_private_fields_and_blocks_invisible_or_oversized_scope() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let direct = direct_preview_conversion(&f, ACCOUNT, machine).await;
    let markers = private_markers(&f, &direct, &setup);
    let hidden_schedule = Uuid::now_v7();
    assert_eq!(
        sqlx::query(
            "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,
                                    next_fire_at,memory_domain)
             values($1,$2,'private-hidden-schedule',true,'0 11 * * *','UTC',
                    jsonb_build_object('kind','existing_session',
                                       'conversation_id',$3::uuid::text),
                    'private hidden prompt', $4, 'personal')",
        )
        .bind(hidden_schedule)
        .bind(owner)
        .bind(setup.chat)
        .bind(now + chrono::TimeDelta::days(1))
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let hidden_chat = testkit::seed_conversation(&f.pool, owner, machine).await;
    assert_eq!(
        sqlx::query(
            "update conversations set harness='opencode', model=$2,
                    title='private-hidden-chat', workdir='/tmp/private-hidden',
                    memory_domain='work', side_of=$3
              where id=$1",
        )
        .bind(hidden_chat)
        .bind(MODEL)
        .bind(setup.chat)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        sqlx::query("update machines set name='/tmp/private-machine-name' where id=$1")
            .bind(machine)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let before = conversion_state(&f, ACCOUNT).await;
    let requests_before = request_count(&f).await;
    let hidden = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(hidden["value_complete"], false);
    assert!(hidden["read_proof"].is_null());
    assert_eq!(hidden["actions"], json!(["read"]));
    assert_eq!(hidden["value"]["affected"]["complete"], false);
    assert_eq!(
        hidden["value"]["affected"],
        json!({
            "complete": false,
            "chats_count": 1,
            "rules_count": 1,
            "schedules_count": 2,
            "enabled_schedules_count": 1
        })
    );
    let incomplete: Vec<&str> = hidden["value"]["incomplete"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(incomplete.contains(&"hidden_chat"), "{hidden}");
    assert!(incomplete.contains(&"hidden_schedule"), "{hidden}");
    let text = hidden.to_string();
    assert!(!text.contains(&hidden_chat.to_string()));
    assert!(!text.contains(&hidden_schedule.to_string()));
    assert!(!text.contains("private-hidden-chat"));
    assert!(!text.contains("private-hidden-schedule"));
    assert!(!text.contains("private hidden prompt"));
    assert!(!text.contains("/tmp/private-machine-name"));
    assert!(!text.contains("/tmp/private-hidden"));
    assert_no_markers(&text, &markers);
    let refused = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &proposal_args(
            ACCOUNT,
            machine,
            &hidden,
            "hidden scope proposal",
            "legacy-conversion-hidden-key",
        ),
    )
    .await;
    assert_eq!(refused.error_code, "invalid_arguments");
    assert_eq!(request_count(&f).await, requests_before);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    scheduler.release().await;

    let pool2 = testkit::db().await;
    let (f2, _data_tx2, _data_down2, mut scheduler2) = legacy_conversion_fixture(pool2).await;
    let owner2 = f2.scope().owner;
    let machine2 = f2.scope().machine;
    let (_, execution2, generation2) = reader(&f2, owner2, "ask", None).await;
    let now2 = f2.now().await;
    let _ = setup_legacy_conversion(&f2, ACCOUNT, now2).await;
    assert_eq!(
        sqlx::query(
            "insert into conversations(id,owner_id,machine_id,harness,workdir,model,title,
                                        memory_domain)
             select gen_random_uuid(),$1,$2,'opencode','/tmp/w',$3,
                    'private-oversized-'||g,'work'
               from generate_series(1,140) g",
        )
        .bind(owner2)
        .bind(machine2)
        .bind(MODEL)
        .execute(&f2.pool)
        .await
        .unwrap()
        .rows_affected(),
        140
    );
    assert_eq!(
        sqlx::query(
            "insert into quota_binding_overrides
               (owner_id,machine_id,harness,group_kind,provider_group,target_kind,
                target_subscription,target_account,revision)
             select $1,$2,'opencode','prefix','oversized-group-'||g,'pair',
                    'opencode',$3,1
               from generate_series(1,140) g",
        )
        .bind(owner2)
        .bind(machine2)
        .bind(ACCOUNT)
        .execute(&f2.pool)
        .await
        .unwrap()
        .rows_affected(),
        140
    );
    let oversized_before = conversion_state(&f2, ACCOUNT).await;
    let oversized = read_ok(&f2, execution2, generation2, read_args(ACCOUNT, machine2)).await;
    assert_eq!(oversized["value_complete"], false);
    assert_eq!(oversized["actions"], json!(["read"]));
    assert!(oversized["read_proof"].is_null());
    assert_eq!(oversized["value"]["affected"]["complete"], false);
    assert_eq!(
        oversized["value"]["affected"],
        json!({
            "complete": false,
            "chats_count": 141,
            "rules_count": 141,
            "schedules_count": 2,
            "enabled_schedules_count": 1
        })
    );
    assert_eq!(oversized["value"]["incomplete"], json!(["response_budget"]));
    assert!(oversized["value"]["affected"].get("chats").is_none());
    assert!(oversized["value"]["affected"].get("rules").is_none());
    assert!(oversized["value"]["affected"].get("schedules").is_none());
    assert!(serde_json::to_vec(&oversized).unwrap().len() <= 32 * 1024);
    let proofs: i64 = sqlx::query_scalar("select count(*) from settings_read_proofs")
        .fetch_one(&f2.pool)
        .await
        .unwrap();
    assert_eq!(proofs, 0);
    let refused = call_tool(
        &f2,
        execution2,
        generation2,
        "settings.propose",
        &proposal_args(
            ACCOUNT,
            machine2,
            &oversized,
            "oversized scope proposal",
            "legacy-conversion-oversized-key",
        ),
    )
    .await;
    assert_eq!(refused.error_code, "invalid_arguments");
    assert_eq!(request_count(&f2).await, 0);
    assert_eq!(conversion_state(&f2, ACCOUNT).await, oversized_before);
    assert!(scheduler2.still_held().await);
    scheduler2.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_suspends_new_session_go_executor_schedule_once() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let affected_schedule = Uuid::now_v7();
    let unrelated_schedule = Uuid::now_v7();
    for (id, name, model) in [
        (affected_schedule, "private-new-session-go", MODEL),
        (
            unrelated_schedule,
            "private-new-session-outside",
            "opencode/outside-model",
        ),
    ] {
        let target = json!({
            "kind": "new_session",
            "machine_id": machine.to_string(),
            "workdir": "/tmp/synthetic-new-session",
            "executor": {
                "harness": "opencode",
                "model": model,
                "effort": "medium"
            }
        });
        assert_eq!(
            sqlx::query(
                "insert into schedules
                   (id,owner_id,name,enabled,cron,timezone,target,prompt,next_fire_at,
                    memory_domain)
                 values($1,$2,$3,true,'0 13 * * *','UTC',$4::jsonb,$5,$6,'work')",
            )
            .bind(id)
            .bind(owner)
            .bind(name)
            .bind(serde_json::to_string(&target).unwrap())
            .bind(format!("{name} prompt"))
            .bind(now + chrono::TimeDelta::days(1))
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
            1
        );
    }
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(read["value_complete"], true);
    assert!(read["read_proof"].is_string());
    let schedules = read["value"]["affected"]["schedules"].as_array().unwrap();
    assert_eq!(schedules.len(), 3, "{read}");
    let affected_row = schedules
        .iter()
        .find(|row| row["schedule_id"] == json!(affected_schedule.to_string()))
        .expect("new_session Go executor schedule in affected scope");
    assert_eq!(affected_row["enabled"], true);
    assert_eq!(affected_row["will_suspend"], true);
    assert!(
        !read.to_string().contains(&unrelated_schedule.to_string()),
        "{read}"
    );
    let suspended: Vec<Uuid> = read["value"]["proposed"]["schedules_suspended"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(|value| Uuid::parse_str(value).unwrap())
        .collect();
    assert!(suspended.contains(&setup.schedule_enabled));
    assert!(suspended.contains(&affected_schedule));
    assert!(!suspended.contains(&setup.schedule_disabled));
    assert!(!suspended.contains(&unrelated_schedule));

    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "new_session Go executor conversion",
            "legacy-conversion-new-session-key",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");

    assert_eq!(schedule_row(&f, affected_schedule).await, (false, 2, 2));
    assert_eq!(schedule_event_count(&f, affected_schedule).await, 1);
    assert_eq!(
        schedule_row(&f, setup.schedule_enabled).await,
        (false, 2, 2)
    );
    assert_eq!(schedule_event_count(&f, setup.schedule_enabled).await, 1);
    assert_eq!(
        schedule_row(&f, setup.schedule_disabled).await,
        (false, 1, 1)
    );
    assert_eq!(schedule_event_count(&f, setup.schedule_disabled).await, 0);
    assert_eq!(schedule_row(&f, unrelated_schedule).await, (true, 1, 1));
    assert_eq!(schedule_event_count(&f, unrelated_schedule).await, 0);
    let schedule_rows: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(schedule_rows, 4);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

async fn delayed_stale_case(
    mutate: impl AsyncFnOnce(&mut Fixture, &LegacySetup) -> String,
) -> (String, Value) {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(read["value"]["status"], "ready", "{read}");
    let args = proposal_args(
        ACCOUNT,
        machine,
        &read,
        "synthetic delayed legacy conversion",
        "legacy-conversion-delayed-key",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let note = mutate(&mut f, &setup).await;
    let after_mutation = conversion_state(&f, ACCOUNT).await;
    let expected_visible = if note == "schedule_change_and_return" {
        3
    } else {
        1
    };
    let mut expected_after = before.clone();
    if expected_visible != 1 {
        let rows = expected_after["schedules"].as_array_mut().unwrap();
        let row = rows
            .iter_mut()
            .find(|row| row["id"] == json!(setup.schedule_enabled.to_string()))
            .expect("enabled schedule row");
        row["visible_revision"] = json!(expected_visible);
    }
    assert_eq!(
        after_mutation, expected_after,
        "{note}: unexpected mutation before apply"
    );
    let schedule_rows: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(schedule_rows, 2, "{note}");
    run_settings_change_job(&f, conversation, request).await;
    let state = request_state(&f, request).await;
    assert_eq!(state, "setting_changed", "{note}");
    assert_eq!(
        conversion_state(&f, ACCOUNT).await,
        after_mutation,
        "{note}"
    );
    let lifecycle_mode: Option<String> = sqlx::query_scalar(
        "select mode from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(ACCOUNT)
    .fetch_optional(&f.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_mode.as_deref(), Some("legacy"), "{note}");
    let scopes: i64 = sqlx::query_scalar(
        "select count(*) from quota_pair_legacy_scopes
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(ACCOUNT)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(scopes, 0, "{note}");
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!(
        (enabled, revision, visible),
        (true, 1, expected_visible),
        "{note}"
    );
    assert_eq!(schedule_event_count(&f, setup.schedule_enabled).await, 0);
    assert_eq!(request_count(&f).await, 1, "{note}");
    assert!(scheduler.still_held().await);
    scheduler.release().await;
    (note, before)
}

#[tokio::test]
async fn go_legacy_conversion_delayed_stale_scope_access_schedule_rule_and_free_block() {
    let (_, _) = delayed_stale_case(async |f: &mut Fixture, _setup: &LegacySetup| {
        let owner = f.scope().owner;
        let other = machines::add(&f.pool, owner, "synthetic-other-scope")
            .await
            .unwrap();
        sqlx::query(
            "update machine_harnesses set account='other-account'
              where machine_id=$1 and harness='opencode'",
        )
        .bind(f.scope().machine)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,account)
             values($1,'opencode','opencode','OpenCode',$2)
             on conflict (machine_id,harness) do update set
               provider=excluded.provider,title=excluded.title,account=excluded.account",
        )
        .bind(other.machine_id)
        .bind(ACCOUNT)
        .execute(&f.pool)
        .await
        .unwrap();
        "scope_same_count".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(async |f: &mut Fixture, _setup: &LegacySetup| {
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
        "role_change_and_return".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(async |f: &mut Fixture, _setup: &LegacySetup| {
        let original = sqlx::query_scalar::<_, String>("select name from machines where id=$1")
            .bind(f.scope().machine)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        sqlx::query("update machines set name='synthetic-renamed' where id=$1")
            .bind(f.scope().machine)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("update machines set name=$2 where id=$1")
            .bind(f.scope().machine)
            .bind(original)
            .execute(&f.pool)
            .await
            .unwrap();
        "machine_access_change_and_return".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(async |f: &mut Fixture, setup: &LegacySetup| {
        let original = sqlx::query_scalar::<_, String>(
            "select name from schedules where id=$1 and owner_id=$2",
        )
        .bind(setup.schedule_enabled)
        .bind(f.scope().owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        sqlx::query("update schedules set name='private-changed-schedule' where id=$1")
            .bind(setup.schedule_enabled)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("update schedules set name=$2 where id=$1")
            .bind(setup.schedule_enabled)
            .bind(original)
            .execute(&f.pool)
            .await
            .unwrap();
        "schedule_change_and_return".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(async |f: &mut Fixture, setup: &LegacySetup| {
        sqlx::query(
            "update quota_binding_overrides set target_account='other-account'
              where owner_id=$1 and machine_id=$2 and harness=$3 and group_kind='prefix'
                and provider_group=$4",
        )
        .bind(f.scope().owner)
        .bind(setup.rule_machine)
        .bind(&setup.rule_harness)
        .bind(&setup.rule_group)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "update quota_binding_overrides set target_account=$5
              where owner_id=$1 and machine_id=$2 and harness=$3 and group_kind='prefix'
                and provider_group=$4",
        )
        .bind(f.scope().owner)
        .bind(setup.rule_machine)
        .bind(&setup.rule_harness)
        .bind(&setup.rule_group)
        .bind(ACCOUNT)
        .execute(&f.pool)
        .await
        .unwrap();
        "rule_change_and_return".to_owned()
    })
    .await;
    let (_, _) = delayed_stale_case(async |f: &mut Fixture, _setup: &LegacySetup| {
        let original = sqlx::query_scalar::<_, DateTime<Utc>>(
            "select resets_at from free_tier_exhaustions
              where machine_id=$1 and harness='opencode' and provider='opencode' and account=''",
        )
        .bind(f.scope().machine)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "update free_tier_exhaustions set resets_at=resets_at + interval '1 minute'
              where machine_id=$1 and harness='opencode' and provider='opencode' and account=''",
        )
        .bind(f.scope().machine)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "update free_tier_exhaustions set resets_at=$2
              where machine_id=$1 and harness='opencode' and provider='opencode' and account=''",
        )
        .bind(f.scope().machine)
        .bind(original)
        .execute(&f.pool)
        .await
        .unwrap();
        "free_block_change_and_return".to_owned()
    })
    .await;
}

#[tokio::test]
async fn go_legacy_conversion_revalidates_at_owner_allow_and_direct_poll_gate() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let args = proposal_args(
        ACCOUNT,
        machine,
        &read,
        "synthetic stale consent",
        "legacy-conversion-consent-key",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let original = sqlx::query_scalar::<_, String>("select name from schedules where id=$1")
        .bind(setup.schedule_enabled)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    sqlx::query("update schedules set name='private-consent-changed' where id=$1")
        .bind(setup.schedule_enabled)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update schedules set name=$2 where id=$1")
        .bind(setup.schedule_enabled)
        .bind(original)
        .execute(&f.pool)
        .await
        .unwrap();
    let after_mutation = conversion_state(&f, ACCOUNT).await;
    let mut expected_after = before.clone();
    let rows = expected_after["schedules"].as_array_mut().unwrap();
    let row = rows
        .iter_mut()
        .find(|row| row["id"] == json!(setup.schedule_enabled.to_string()))
        .expect("enabled schedule row");
    row["visible_revision"] = json!(3);
    assert_eq!(
        after_mutation, expected_after,
        "consent mutation must change only visible revision 1 -> 3"
    );
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled, revision, visible), (true, 1, 3));
    let schedule_rows: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(schedule_rows, 2);
    assert_eq!(schedule_event_count(&f, setup.schedule_enabled).await, 0);
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    let rejection: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(rejection.as_deref(), Some("setting_changed"));
    assert_eq!(conversion_state(&f, ACCOUNT).await, after_mutation);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(conversion_state(&f, ACCOUNT).await, after_mutation);
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled, revision, visible), (true, 1, 3));
    assert_eq!(schedule_event_count(&f, setup.schedule_enabled).await, 0);
    scheduler.release().await;

    let pool2 = testkit::db().await;
    let (f2, _data_tx2, _data_down2, mut scheduler2) = legacy_conversion_fixture(pool2).await;
    let owner2 = f2.scope().owner;
    let machine2 = f2.scope().machine;
    let (conversation2, execution2, generation2) = reader(&f2, owner2, "ask", None).await;
    let now2 = f2.now().await;
    let _ = setup_legacy_conversion(&f2, ACCOUNT, now2).await;
    let before2 = conversion_state(&f2, ACCOUNT).await;
    let read2 = read_ok(&f2, execution2, generation2, read_args(ACCOUNT, machine2)).await;
    let pending2 = propose_ok(
        &f2,
        execution2,
        generation2,
        &proposal_args(
            ACCOUNT,
            machine2,
            &read2,
            "synthetic direct poll gate",
            "legacy-conversion-direct-gate",
        ),
    )
    .await;
    let request2 = Uuid::parse_str(pending2["request_id"].as_str().unwrap()).unwrap();
    let mut app = f2.hub.app().clone();
    app.release = ReleaseGates::tests_with_go_native_execution();
    let restricted = TestClient::in_process(router(app)).as_owner();
    let response = restricted
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation2}/requests/{request2}/decision"),
            Some("legacy-conversion-gate-denied"),
            Some(json!({"kind": "permission", "behavior": "allow", "message": null})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let rejection2: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request2)
            .fetch_optional(&f2.pool)
            .await
            .unwrap();
    assert_eq!(rejection2.as_deref(), Some("setting_changed"));
    run_settings_change_job(&f2, conversation2, request2).await;
    assert_eq!(request_state(&f2, request2).await, "setting_changed");
    assert_eq!(conversion_state(&f2, ACCOUNT).await, before2);
    assert!(scheduler2.still_held().await);
    scheduler2.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_deadline_during_write_rolls_back_everything_and_replays_terminal() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let args = proposal_args(
        ACCOUNT,
        machine,
        &read,
        "synthetic deadline legacy conversion",
        "legacy-conversion-deadline-key",
    );
    let pending = propose_ok(&f, execution, generation, &args).await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);

    sqlx::query("create sequence go_legacy_conversion_deadline_hits")
        .execute(&f.pool)
        .await
        .unwrap();
    let before_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_legacy_conversion_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(before_sequence, (1, false));
    let probe = format!(
        "create or replace function go_legacy_conversion_deadline_probe() returns trigger
          language plpgsql as $probe$
         begin
           perform nextval('go_legacy_conversion_deadline_hits');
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
        "create trigger go_legacy_conversion_deadline_trigger
           before update on quota_pair_lifecycle
           for each row
           when (OLD.owner_id = '{}'::uuid and OLD.account = '{ACCOUNT}'
                 and NEW.mode = 'named')
           execute function go_legacy_conversion_deadline_probe()",
        owner
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger))
        .execute(&f.pool)
        .await
        .unwrap();

    run_settings_change_job(&f, conversation, request).await;
    let after_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_legacy_conversion_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(after_sequence, (1, true));
    assert_eq!(request_state(&f, request).await, "expired");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled, revision, visible), (true, 1, 1));
    assert_eq!(schedule_event_count(&f, setup.schedule_enabled).await, 0);
    let lifecycle_mode: String = sqlx::query_scalar(
        "select mode from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(ACCOUNT)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_mode, "legacy");

    let replay = propose_ok(&f, execution, generation, &args).await;
    assert_eq!(replay["state"], "expired");
    assert_eq!(replay["replayed"], true);
    let sequence_after_replay: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_legacy_conversion_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(sequence_after_replay, after_sequence);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    assert_eq!(request_count(&f).await, 1);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

async fn schedule_dependency_rows(pool: &PgPool, owner: Uuid) -> Vec<(String, i64)> {
    sqlx::query_as(
        "select scope_key, generation
           from settings_dependency_generations
          where scope_key like 'value:go_legacy_schedules_chat:' || $1::uuid::text || ':%'
             or scope_key like 'value:go_legacy_schedules_machine:' || $1::uuid::text || ':%'
          order by scope_key",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn schedule_dependency_expected(owner: Uuid, entries: &[(&str, Uuid, i64)]) -> Vec<(String, i64)> {
    let mut rows: Vec<(String, i64)> = entries
        .iter()
        .map(|(kind, id, generation)| {
            (
                format!("value:go_legacy_schedules_{kind}:{owner}:{id}"),
                *generation,
            )
        })
        .collect();
    rows.sort();
    rows
}

async fn insert_synthetic_schedule(pool: &PgPool, owner: Uuid, target: Value) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at)
         values($1,$2,'s','0 9 * * *','UTC',$3,'p',now())",
    )
    .bind(id)
    .bind(owner)
    .bind(target)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn update_synthetic_schedule_target(pool: &PgPool, id: Uuid, target: Value) {
    assert_eq!(
        sqlx::query("update schedules set target=$2 where id=$1")
            .bind(id)
            .bind(target)
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
}

async fn delete_synthetic_schedule(pool: &PgPool, id: Uuid) {
    assert_eq!(
        sqlx::query("delete from schedules where id=$1")
            .bind(id)
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
}

async fn add_hidden_rows(
    f: &Fixture,
    setup: &LegacySetup,
    now: DateTime<Utc>,
    count: usize,
    tag: &str,
) -> Vec<Uuid> {
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let mut ids = Vec::new();
    for index in 0..count {
        let schedule = Uuid::now_v7();
        ids.push(schedule);
        assert_eq!(
            sqlx::query(
                "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,
                                        next_fire_at,memory_domain)
                 values($1,$2,$3,true,'0 11 * * *','UTC',
                        jsonb_build_object('kind','existing_session',
                                           'conversation_id',$4::uuid::text),
                        'private hidden prompt', $5, 'personal')",
            )
            .bind(schedule)
            .bind(owner)
            .bind(format!("private-hidden-{tag}-schedule-{index}"))
            .bind(setup.chat)
            .bind(now + chrono::TimeDelta::days(1))
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
            1
        );
        let chat = Uuid::now_v7();
        ids.push(chat);
        assert_eq!(
            sqlx::query(
                "insert into conversations
                   (id,owner_id,machine_id,harness,workdir,model,title,memory_domain)
                 values($1,$2,$3,'opencode','/tmp/private-hidden',$4,$5,'personal')",
            )
            .bind(chat)
            .bind(owner)
            .bind(machine)
            .bind(MODEL)
            .bind(format!("private-hidden-{tag}-chat-{index}"))
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
            1
        );
        assert_eq!(
            sqlx::query(
                "insert into quota_binding_overrides
                   (owner_id,machine_id,harness,group_kind,provider_group,target_kind,
                    target_subscription,target_account,revision)
                 values($1,$2,'opencode','prefix',$3,'pair','opencode',$4,1)",
            )
            .bind(owner)
            .bind(machine)
            .bind(format!("hidden..{tag}-{index}"))
            .bind(ACCOUNT)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
            1
        );
    }
    ids
}

#[tokio::test]
async fn go_legacy_conversion_incomplete_counts_only_visible_items() {
    let expected_affected = json!({
        "complete": false,
        "chats_count": 1,
        "rules_count": 1,
        "schedules_count": 2,
        "enabled_schedules_count": 1
    });
    let mut reads = Vec::new();
    for (count, tag) in [(1usize, "one"), (3usize, "three")] {
        let pool = testkit::db().await;
        let (f, _data_tx, _data_down, mut scheduler) = legacy_conversion_fixture(pool).await;
        let owner = f.scope().owner;
        let machine = f.scope().machine;
        let (_, execution, generation) = reader(&f, owner, "ask", None).await;
        let now = f.now().await;
        let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
        let hidden_ids = add_hidden_rows(&f, &setup, now, count, tag).await;
        let before = conversion_state(&f, ACCOUNT).await;
        let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
        assert_eq!(read["value_complete"], false);
        assert!(read["read_proof"].is_null());
        assert_eq!(read["actions"], json!(["read"]));
        assert_eq!(read["value"]["affected"], expected_affected);
        let incomplete: Vec<&str> = read["value"]["incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(incomplete.contains(&"hidden_chat"), "{read}");
        assert!(incomplete.contains(&"hidden_schedule"), "{read}");
        assert!(incomplete.contains(&"hidden_rule"), "{read}");
        let text = read.to_string();
        for id in &hidden_ids {
            assert!(!text.contains(&id.to_string()), "{id}: {text}");
        }
        assert!(!text.contains("private-hidden-"));
        assert!(!text.contains("hidden.."));
        assert_eq!(conversion_state(&f, ACCOUNT).await, before);
        reads.push(read);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }
    assert_eq!(reads[0]["value"]["affected"], reads[1]["value"]["affected"]);
}

async fn scope_enter_leave(f: &Fixture, machine: Uuid) {
    assert_eq!(
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,account)
             values($1,'pi','opencode','OpenCode',$2)",
        )
        .bind(machine)
        .bind(ACCOUNT)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let middle = direct_preview_conversion(f, ACCOUNT, machine).await;
    assert_eq!(middle["status"], "ready", "{middle}");
    assert_eq!(
        middle["required_legacy_scopes"].as_array().unwrap().len(),
        2,
        "{middle}"
    );
    assert_eq!(
        sqlx::query("delete from machine_harnesses where machine_id=$1 and harness='pi'")
            .bind(machine)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let end = direct_preview_conversion(f, ACCOUNT, machine).await;
    assert_eq!(end["status"], "ready", "{end}");
    assert_eq!(
        end["required_legacy_scopes"].as_array().unwrap().len(),
        1,
        "{end}"
    );
    assert_eq!(
        end["required_legacy_scopes"],
        direct_preview_conversion(f, ACCOUNT, machine).await["required_legacy_scopes"]
    );
}

#[tokio::test]
async fn go_legacy_conversion_scope_change_and_return_invalidates_every_consent_stage() {
    // Этап предложения: сохранённое доказательство не переживает появление и
    // исчезновение подходящей области на уже существующей машине владельца.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    scope_enter_leave(&f, machine).await;
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "scope changed at proposal",
            "legacy-conversion-scope-proposal",
        ),
    )
    .await;
    assert_eq!(response.error_code, "invalid_arguments", "{response:?}");
    assert!(
        response.error_message.contains("refresh_selection"),
        "{}",
        response.error_message
    );
    assert_eq!(request_count(&f).await, 0);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    scheduler.release().await;

    // Этап согласия владельца: согласие должно быть окончательно отклонено до применения.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "scope changed at consent",
            "legacy-conversion-scope-consent",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    scope_enter_leave(&f, machine).await;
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
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled, revision, visible), (true, 1, 1));
    scheduler.release().await;

    // Этап отложенного применения: тот же возврат после сохранённого согласия не должен применяться.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "scope changed at apply",
            "legacy-conversion-scope-apply",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    scope_enter_leave(&f, machine).await;
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled, revision, visible), (true, 1, 1));
    assert_eq!(schedule_event_count(&f, setup.schedule_enabled).await, 0);
    scheduler.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_chat_model_binding_and_visibility_changes_return_invalidate() {
    // Этап предложения со сменой и возвратом модели.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(
        sqlx::query("update conversations set model='private-non-go-model' where id=$1")
            .bind(setup.chat)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let middle = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(middle["affected"]["chats"].as_array().unwrap().len(), 0);
    assert_eq!(middle["affected"]["schedules"].as_array().unwrap().len(), 0);
    assert_eq!(
        sqlx::query("update conversations set model=$2 where id=$1")
            .bind(setup.chat)
            .bind(MODEL)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let end = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(end["affected"]["chats"].as_array().unwrap().len(), 1);
    assert_eq!(end["affected"]["schedules"].as_array().unwrap().len(), 2);
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "model changed at proposal",
            "legacy-conversion-model-proposal",
        ),
    )
    .await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(response.error_message.contains("refresh_selection"));
    assert_eq!(request_count(&f).await, 0);
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    scheduler.release().await;

    // Отложенное применение: смена и возврат модели.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "model changed at apply",
            "legacy-conversion-model-apply",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(
        sqlx::query("update conversations set model='private-non-go-model' where id=$1")
            .bind(setup.chat)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let middle = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(middle["affected"]["chats"].as_array().unwrap().len(), 0);
    assert_eq!(
        sqlx::query("update conversations set model=$2 where id=$1")
            .bind(setup.chat)
            .bind(MODEL)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let end = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(end["affected"]["chats"].as_array().unwrap().len(), 1);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    scheduler.release().await;

    // Отложенное применение: вставка и удаление привязки go_chat_bindings.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "binding changed at apply",
            "legacy-conversion-binding-apply",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(
        sqlx::query(
            "insert into go_chat_bindings
               (conversation_id,owner_id,machine_id,harness,account,profile_id,
                current_binding_revision,last_account_revision,last_catalog_generation)
             values($1,$2,$3,'opencode',$4,$5,$6,1,1)",
        )
        .bind(setup.chat)
        .bind(owner)
        .bind(machine)
        .bind(ACCOUNT)
        .bind(Uuid::now_v7())
        .bind(Uuid::now_v7())
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let middle = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(middle["affected"]["chats"].as_array().unwrap().len(), 0);
    assert_eq!(middle["affected"]["schedules"].as_array().unwrap().len(), 0);
    assert_eq!(
        sqlx::query("delete from go_chat_bindings where conversation_id=$1")
            .bind(setup.chat)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let end = direct_preview_conversion(&f, ACCOUNT, machine).await;
    assert_eq!(end["affected"]["chats"].as_array().unwrap().len(), 1);
    assert_eq!(end["affected"]["schedules"].as_array().unwrap().len(), 2);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    let bindings: i64 = sqlx::query_scalar("select count(*) from go_chat_bindings")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(bindings, 0);
    scheduler.release().await;

    // Отложенное применение: смена и возврат видимости через side_of.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let before = conversion_state(&f, ACCOUNT).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "visibility changed at apply",
            "legacy-conversion-visibility-apply",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(
        sqlx::query("update conversations set side_of=$2 where id=$1")
            .bind(setup.chat)
            .bind(conversation)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let hidden = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(hidden["value_complete"], false);
    assert!(hidden["read_proof"].is_null());
    assert_eq!(hidden["value"]["affected"]["chats_count"], 0);
    assert_eq!(hidden["value"]["affected"]["schedules_count"], 0);
    assert!(
        hidden["value"]["incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "hidden_chat"),
        "{hidden}"
    );
    assert_eq!(
        sqlx::query("update conversations set side_of=null where id=$1")
            .bind(setup.chat)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let end = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    assert_eq!(end["value_complete"], true);
    assert!(end["read_proof"].is_string());
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(conversion_state(&f, ACCOUNT).await, before);
    scheduler.release().await;
}

#[tokio::test]
async fn go_legacy_conversion_unrelated_changes_and_same_machine_refresh_do_not_reject() {
    // Несвязанные изменения на другой машине или харнессе и смена несовпадающей
    // модели на том же харнессе не должны отзывать предложение.
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "unrelated changes stay applied",
            "legacy-conversion-unrelated-apply",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    let other = machines::add(&f.pool, owner, "synthetic-unrelated-machine")
        .await
        .unwrap();
    let other_chat = Uuid::now_v7();
    assert_eq!(
        sqlx::query(
            "insert into conversations
               (id,owner_id,machine_id,harness,workdir,model,title,memory_domain)
             values($1,$2,$3,'opencode','/tmp/unrelated',$4,'unrelated chat','work')",
        )
        .bind(other_chat)
        .bind(owner)
        .bind(other.machine_id)
        .bind(MODEL)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let same_machine_non_go = Uuid::now_v7();
    assert_eq!(
        sqlx::query(
            "insert into conversations
               (id,owner_id,machine_id,harness,workdir,model,title,memory_domain)
             values($1,$2,$3,'opencode','/tmp/unrelated','claude/private-model',
                    'same machine non-go','work')",
        )
        .bind(same_machine_non_go)
        .bind(owner)
        .bind(machine)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        sqlx::query("update conversations set model='other/private-model' where id=$1")
            .bind(same_machine_non_go)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_eq!(
        sqlx::query(
            "insert into quota_binding_overrides
               (owner_id,machine_id,harness,group_kind,provider_group,target_kind,
                target_subscription,target_account,revision)
             values($1,$2,'opencode','prefix','opencode-go','pair','opencode',
                    'other-account',1)",
        )
        .bind(owner)
        .bind(other.machine_id)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let unrelated_schedule = Uuid::now_v7();
    assert_eq!(
        sqlx::query(
            "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,
                                    next_fire_at,memory_domain)
             values($1,$2,'unrelated schedule',true,'0 12 * * *','UTC',
                    jsonb_build_object('kind','existing_session',
                                       'conversation_id',$3::uuid::text),
                    'unrelated prompt', $4, 'work')",
        )
        .bind(unrelated_schedule)
        .bind(owner)
        .bind(other_chat)
        .bind(now + chrono::TimeDelta::days(1))
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        sqlx::query("update schedules set name='renamed unrelated schedule' where id=$1")
            .bind(unrelated_schedule)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    let lifecycle_mode: String = sqlx::query_scalar(
        "select mode from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(ACCOUNT)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_mode, "named");
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled, revision, visible), (false, 2, 2));
    scheduler.release().await;

    // Обычный отчёт машины с тем же составом харнессов не должен двигать
    // поколение состава областей и отклонять правильный перевод.
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down, scheduler) = legacy_conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let setup = setup_legacy_conversion(&f, ACCOUNT, now).await;
    let read = read_ok(&f, execution, generation, read_args(ACCOUNT, machine)).await;
    let pending = propose_ok(
        &f,
        execution,
        generation,
        &proposal_args(
            ACCOUNT,
            machine,
            &read,
            "same refresh stays applied",
            "legacy-conversion-refresh-apply",
        ),
    )
    .await;
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    let mut same_report = report("same-refresh", Some(launch_declarations()), Some(catalog()));
    same_report.harnesses.push(pb::HarnessInfo {
        harness: "opencode".into(),
        provider: "opencode".into(),
        title: "OpenCode".into(),
        account: ACCOUNT.into(),
        ..Default::default()
    });
    publish(&f.hub, &f.machine, &mut f.peer, same_report).await;
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    let (enabled, revision, visible) = schedule_row(&f, setup.schedule_enabled).await;
    assert_eq!((enabled, revision, visible), (false, 2, 2));
    scheduler.release().await;
}
