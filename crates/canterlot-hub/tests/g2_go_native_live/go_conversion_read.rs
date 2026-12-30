//! Безопасный предпросмотр перехода Go через settings.read: паритет с
//! прямым предпросмотром владельца, границы доступа, приватность и отсутствие
//! побочных эффектов.

use std::collections::BTreeSet;
use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    config::{LimitsConfig, MemoryConfig, SchedulerConfig, SessionToolsConfig},
    executions,
    go_sources::GoConversionPreviewBody,
    http::router,
    machines,
    session_tools::{ToolContext, ToolErrorCode, settle::SettleConfig},
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::worker_data_client::WorkerDataClient;
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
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

async fn conversion_fixture(
    pool: PgPool,
) -> (Fixture, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
    let (mut f, data_tx, data_down) =
        Fixture::with_start_data_scheduler(pool, catalog(), long_scheduler()).await;
    f.report("with-launch", launch_declarations(), catalog())
        .await;
    (f, data_tx, data_down)
}

async fn conversion_fixture_with_session_tools(
    pool: PgPool,
) -> (Fixture, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
    let (mut f, data_tx, data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    f.report("with-launch", launch_declarations(), catalog())
        .await;
    (f, data_tx, data_down)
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

fn selector_body(kind: &str, account: &str, machine: Uuid) -> Value {
    json!({
        "setting": "go_conversion",
        "go_conversion": {
            "kind": kind,
            "account": account,
            "polling_machine_id": machine.to_string(),
        },
    })
}

async fn read_conversion(
    f: &Fixture,
    execution: Uuid,
    generation: i64,
    kind: &str,
    account: &str,
    machine: Uuid,
) -> pb::AgentCallResponse {
    call_tool(
        f,
        execution,
        generation,
        "settings.read",
        &selector_body(kind, account, machine),
    )
    .await
}

async fn read_conversion_ok(
    f: &Fixture,
    execution: Uuid,
    generation: i64,
    kind: &str,
    account: &str,
    machine: Uuid,
) -> Value {
    let response = read_conversion(f, execution, generation, kind, account, machine).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    serde_json::from_str(&response.result_json).expect("go_conversion json")
}

fn pwa_client(f: &Fixture) -> TestClient {
    TestClient::in_process(router(f.hub.app().clone())).as_owner()
}

async fn direct_preview(f: &Fixture, kind: &str, account: &str, machine: Uuid) -> Value {
    let body = GoConversionPreviewBody {
        kind: match kind {
            "fresh" => canterlot_hub::go_sources::GoConversionKind::Fresh,
            "conversion" => canterlot_hub::go_sources::GoConversionKind::Conversion,
            _ => canterlot_hub::go_sources::GoConversionKind::Recovery,
        },
        account: account.to_owned(),
        polling_machine_id: machine,
        legacy_scopes: Vec::new(),
    };
    let response = pwa_client(f)
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(serde_json::to_value(body).unwrap()),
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

fn blocker_codes_from_direct(direct: &Value) -> BTreeSet<String> {
    direct["blockers"]
        .as_array()
        .expect("direct blockers")
        .iter()
        .filter_map(|blocker| blocker["code"].as_str().map(str::to_owned))
        .collect()
}

fn blocker_codes_from_settings(read: &Value) -> BTreeSet<String> {
    read["value"]["blocker_codes"]
        .as_array()
        .expect("safe blocker codes")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn direct_markers(f: &Fixture, direct: &Value, extra: &[String]) -> Vec<String> {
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

async fn side_effects(f: &Fixture) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object(
           'requests', (select count(*) from requests),
           'scheduled_jobs', (select count(*) from scheduled_jobs),
           'settings_read_states', (select count(*) from settings_read_states),
           'settings_read_proofs', (select count(*) from settings_read_proofs),
           'settings_proposal_bases', (select count(*) from settings_proposal_bases),
           'settings_proposal_operations', (select count(*) from settings_proposal_operations),
           'go_usage_snapshots', (select count(*) from go_usage_snapshots),
           'go_native_owner_approvals', (select count(*) from go_native_owner_approvals),
           'go_explicit_approvals', (select count(*) from go_explicit_approvals),
           'go_account_permissions', (select count(*) from go_account_permissions),
           'go_request_permission_pins', (select count(*) from go_request_permission_pins),
           'quota_pair_lifecycle', (select count(*) from quota_pair_lifecycle where owner_id=$1),
           'quota_pair_legacy_scopes', (select count(*) from quota_pair_legacy_scopes where owner_id=$1),
           'quota_binding_overrides', (select count(*) from quota_binding_overrides where owner_id=$1),
           'schedules', (select count(*) from schedules where owner_id=$1),
           'routing_policy_revision', (select routing_policy_revision from owners where id=$1),
           'poll_completion_seq', (select coalesce(sum(completion_seq),0) from go_usage_poll_state where owner_id=$1)
         )",
    )
    .bind(f.scope().owner)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

fn assert_parity(read: &Value, direct: &Value, kind: &str, account: &str, machine: Uuid) {
    assert_eq!(read["setting"], "go_conversion");
    assert_eq!(read["actions"], json!(["read"]));
    assert_eq!(read["revision"], 0);
    assert!(read["read_proof"].is_null());
    assert_eq!(read["value"]["kind"], kind);
    assert_eq!(read["value"]["target"]["account"], account);
    assert_eq!(
        read["value"]["target"]["polling_machine_id"],
        machine.to_string()
    );
    assert_eq!(read["value"]["status"], direct["status"]);
    assert_eq!(
        blocker_codes_from_settings(read),
        blocker_codes_from_direct(direct),
        "blockers differ from direct preview: {read} vs {direct}"
    );
    assert_eq!(
        read["value"]["required_legacy_scopes"]
            .as_array()
            .unwrap()
            .len(),
        direct["required_legacy_scopes"].as_array().unwrap().len()
    );
    assert_eq!(read["value"]["proposed"]["applied"], false);
    assert_eq!(read["value"]["saved"]["account"], account);
    assert_eq!(read["saved"], read["value"]["saved"]);
    assert_eq!(read["effective"], read["value"]["proposed"]);
    assert_eq!(read["value"]["paid_readiness"], "not_established");
    assert_eq!(
        read["value"]["proposed"]["paid_readiness"],
        "not_established"
    );
}

#[tokio::test]
async fn go_conversion_read_fresh_matches_direct_preview_without_side_effects() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down) = conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let before = side_effects(&f).await;

    let missing_direct = direct_preview(&f, "fresh", "usage-pi", machine).await;
    let mut missing_read =
        read_conversion_ok(&f, execution, generation, "fresh", "usage-pi", machine).await;
    assert_parity(&missing_read, &missing_direct, "fresh", "usage-pi", machine);
    assert!(blocker_codes_from_settings(&missing_read).contains("snapshot_missing"));
    assert_eq!(missing_read["value"]["pending_work"], "unknown");
    assert_eq!(missing_read["value"]["saved"]["lifecycle"], "none");
    assert!(
        missing_read["value"]["saved"]["polling_machine_id"].is_null(),
        "{missing_read}"
    );
    let markers = direct_markers(&f, &missing_direct, &[]);
    assert_no_markers(&missing_read.to_string(), &markers);
    assert_no_markers(&missing_read["value"].to_string(), &markers);
    missing_read["observed_at"] = Value::Null;
    let missing_again =
        read_conversion_ok(&f, execution, generation, "fresh", "usage-pi", machine).await;
    assert_eq!(missing_again["value"], missing_read["value"]);
    assert_eq!(side_effects(&f).await, before);

    let now = f.now().await;
    let _ = f.reading_at("usage-pi", now, now).await;
    let ready_before = side_effects(&f).await;
    let direct = direct_preview(&f, "fresh", "usage-pi", machine).await;
    assert_eq!(direct["status"], "ready", "{direct}");
    let read = read_conversion_ok(&f, execution, generation, "fresh", "usage-pi", machine).await;
    assert_parity(&read, &direct, "fresh", "usage-pi", machine);
    assert_eq!(read["value"]["blockers"], json!([]));
    assert_eq!(read["value"]["blocker_codes"], json!([]));
    assert_eq!(read["value"]["incomplete"], json!([]));
    assert_eq!(read["value_complete"], true);
    assert_eq!(read["value"]["affected"]["chats"]["count"], 0);
    assert_eq!(read["value"]["affected"]["rules"]["count"], 0);
    assert_eq!(read["value"]["affected"]["schedules"]["count"], 0);
    assert_eq!(read["value"]["proposed"]["effect"], "register_named_pair");
    assert_eq!(
        read["value"]["proposed"]["requires_owner_confirmation"],
        true
    );
    assert_eq!(read["value"]["proposed"]["confirmation_via_mcp"], false);
    assert_eq!(read["value"]["proposed"]["pending_work"], "unknown");
    assert_eq!(read["value"]["saved"]["lifecycle"], "none");
    assert!(
        read["value"]["saved"]["polling_machine_id"].is_null(),
        "{read}"
    );
    let markers = direct_markers(&f, &direct, &["private-conversation-title".to_owned()]);
    assert_no_markers(&read.to_string(), &markers);
    assert_no_markers(&read["value"].to_string(), &markers);
    assert!(read["value"].get("preview_id").is_none());
    assert!(read["value"].get("confirmation_id").is_none());
    assert!(read["value"].get("expected").is_none());
    assert!(read["value"].get("recovery").is_none());
    let again = read_conversion_ok(&f, execution, generation, "fresh", "usage-pi", machine).await;
    assert_eq!(again["value"], read["value"]);
    assert_eq!(side_effects(&f).await, ready_before);

    let deny = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &json!({
            "setting": "go_conversion",
            "after": direct["expected"],
            "reason": "synthetic conversion proposal",
            "base_revision": 0,
        }),
    )
    .await;
    assert_eq!(deny.error_code, "invalid_arguments");
    assert!(deny.error_message.contains("read-only"));
    assert_eq!(side_effects(&f).await, ready_before);
}

#[tokio::test]
async fn go_conversion_read_conversion_matches_direct_preview_blockers_and_summaries() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down) = conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;

    let missing_direct = direct_preview(&f, "conversion", "usage-main", machine).await;
    let missing = read_conversion_ok(
        &f,
        execution,
        generation,
        "conversion",
        "usage-main",
        machine,
    )
    .await;
    assert_parity(
        &missing,
        &missing_direct,
        "conversion",
        "usage-main",
        machine,
    );
    assert!(blocker_codes_from_settings(&missing).contains("legacy_source_missing"));
    assert_eq!(missing["value"]["pending_work"], "unknown");

    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    assert_eq!(
        sqlx::query(
            "insert into quota_pair_lifecycle(owner_id,provider,account,mode,origin)
             values($1,'opencode','usage-main','legacy','converted')",
        )
        .bind(owner)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    assert_eq!(
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,account)
             values($1,'opencode','opencode','OpenCode','usage-main')
             on conflict (machine_id,harness) do update set
               provider=excluded.provider,title=excluded.title,account=excluded.account",
        )
        .bind(machine)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let chat = testkit::seed_conversation(&f.pool, owner, machine).await;
    assert_eq!(
        sqlx::query(
            "update conversations set harness='opencode', model=$2,
                    title='private-chat-title', workdir='/tmp/work'
              where id=$1",
        )
        .bind(chat)
        .bind("opencode-go/deepseek-v4.1-flash")
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let schedule = Uuid::now_v7();
    assert_eq!(
        sqlx::query(
            "insert into schedules(id,owner_id,name,enabled,cron,timezone,target,prompt,next_fire_at)
             values($1,$2,'private-schedule-name',true,'0 9 * * *','UTC',
                    jsonb_build_object('kind','existing_session','conversation_id',$3::uuid::text),
                    'private schedule prompt', now()+interval '1 day')",
        )
        .bind(schedule)
        .bind(owner)
        .bind(chat)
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
             values($1,$2,'opencode','prefix','opencode-go','pair',
                    'opencode','usage-main',1)",
        )
        .bind(owner)
        .bind(machine)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );

    let converted_scopes: i64 = sqlx::query_scalar(
        "select count(*) from quota_pair_legacy_scopes
          where owner_id=$1 and provider='opencode' and account='usage-main'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(converted_scopes, 0);

    let before = side_effects(&f).await;
    let direct = direct_preview(&f, "conversion", "usage-main", machine).await;
    assert_eq!(direct["status"], "ready", "{direct}");
    let direct_chats = direct["affected"]["chats"]
        .as_array()
        .expect("direct affected chats");
    assert_eq!(direct_chats.len(), 1);
    assert_eq!(direct_chats[0]["conversation_id"], json!(chat.to_string()));
    let direct_rules = direct["affected"]["rules"]
        .as_array()
        .expect("direct affected rules");
    assert_eq!(direct_rules.len(), 1);
    assert_eq!(direct_rules[0]["harness"], "opencode");
    assert_eq!(direct_rules[0]["group_kind"], "prefix");
    assert_eq!(direct_rules[0]["provider_group"], "opencode-go");
    assert_eq!(direct_rules[0]["target_kind"], "pair");
    let direct_schedules = direct["affected"]["schedules"]
        .as_array()
        .expect("direct affected schedules");
    assert_eq!(direct_schedules.len(), 1);
    assert_eq!(
        direct_schedules[0]["schedule_id"],
        json!(schedule.to_string())
    );
    assert_eq!(direct_schedules[0]["enabled"], true);
    assert_eq!(
        direct["required_legacy_scopes"].as_array().unwrap().len(),
        1
    );
    let read = read_conversion_ok(
        &f,
        execution,
        generation,
        "conversion",
        "usage-main",
        machine,
    )
    .await;
    assert_parity(&read, &direct, "conversion", "usage-main", machine);
    assert_eq!(read["value"]["status"], "ready");
    assert_eq!(read["value"]["proposed"]["effect"], "convert_legacy_pair");
    assert_eq!(read["value"]["proposed"]["pending_work"], "not_detected");
    assert_eq!(read["value"]["saved"]["lifecycle"], "legacy");
    assert!(
        read["value"]["saved"]["polling_machine_id"].is_null(),
        "{read}"
    );
    assert_eq!(read["value"]["affected"]["chats"]["count"], 1);
    assert_eq!(read["value"]["affected"]["rules"]["count"], 1);
    assert_eq!(read["value"]["affected"]["schedules"]["count"], 1);
    assert_eq!(read["value"]["affected"]["schedules"]["enabled"], 1);
    assert_eq!(read["value"]["affected"]["schedules"]["disabled"], 0);
    assert_eq!(
        read["value"]["affected"]["chats"]["by_harness"],
        json!([{"harness": "opencode", "count": 1}])
    );
    assert_eq!(
        read["value"]["affected"]["rules"]["by_harness"],
        json!([{"harness": "opencode", "count": 1}])
    );
    assert_eq!(
        read["value"]["affected"]["rules"]["by_group_kind"],
        json!([{"group_kind": "prefix", "count": 1}])
    );
    assert_eq!(
        read["value"]["required_legacy_scopes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let markers = direct_markers(
        &f,
        &direct,
        &[
            "private-chat-title".to_owned(),
            "private-schedule-name".to_owned(),
            "opencode-go".to_owned(),
            chat.to_string(),
            schedule.to_string(),
        ],
    );
    assert_no_markers(&read.to_string(), &markers);
    assert_eq!(side_effects(&f).await, before);

    let mut bounded_markers = markers;
    let mut bounded_chat_ids = BTreeSet::new();
    bounded_chat_ids.insert(chat.to_string());
    for index in 0..9 {
        let extra = machines::add(&f.pool, owner, &format!("synthetic-extra-{index}"))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query(
                "insert into machine_harnesses(machine_id,harness,provider,title,account)
                 values($1,'opencode','opencode','OpenCode','usage-main')",
            )
            .bind(extra.machine_id)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
            1
        );
        let extra_chat = Uuid::now_v7();
        let title = format!("private-bounded-chat-{index}");
        assert_eq!(
            sqlx::query(
                "insert into conversations
                   (id,owner_id,machine_id,harness,workdir,model,title)
                 values($1,$2,$3,'opencode','/tmp/w',$4,$5)",
            )
            .bind(extra_chat)
            .bind(owner)
            .bind(extra.machine_id)
            .bind("opencode-go/deepseek-v4.1-flash")
            .bind(&title)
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
                 values($1,$2,'opencode','prefix','opencode-go','pair',
                        'opencode','usage-main',1)",
            )
            .bind(owner)
            .bind(extra.machine_id)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected(),
            1
        );
        bounded_chat_ids.insert(extra_chat.to_string());
        bounded_markers.push(extra_chat.to_string());
        bounded_markers.push(title);
    }
    let polling_sources: i64 = sqlx::query_scalar(
        "select count(*) from go_profile_sources s
           join machines m on m.id=s.machine_id
          where m.owner_id=$1 and s.account='usage-main'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(polling_sources, 1);
    let polling_snapshots: i64 = sqlx::query_scalar(
        "select count(*) from go_usage_snapshots
          where owner_id=$1 and provider='opencode' and account='usage-main'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(polling_snapshots, 1);
    let bounded_before = side_effects(&f).await;
    let bounded_direct = direct_preview(&f, "conversion", "usage-main", machine).await;
    assert_eq!(bounded_direct["status"], "ready", "{bounded_direct}");
    let bounded_direct_chats = bounded_direct["affected"]["chats"]
        .as_array()
        .expect("bounded direct chats");
    assert_eq!(bounded_direct_chats.len(), 10);
    let direct_chat_ids: BTreeSet<String> = bounded_direct_chats
        .iter()
        .filter_map(|chat| chat["conversation_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(direct_chat_ids, bounded_chat_ids);
    let bounded_direct_rules = bounded_direct["affected"]["rules"]
        .as_array()
        .expect("bounded direct rules");
    assert_eq!(bounded_direct_rules.len(), 10);
    assert!(bounded_direct_rules.iter().all(|rule| {
        rule["harness"] == "opencode"
            && rule["group_kind"] == "prefix"
            && rule["provider_group"] == "opencode-go"
            && rule["target_kind"] == "pair"
            && rule["target_account"] == "usage-main"
    }));
    let bounded_direct_schedules = bounded_direct["affected"]["schedules"]
        .as_array()
        .expect("bounded direct schedules");
    assert_eq!(bounded_direct_schedules.len(), 1);
    assert_eq!(
        bounded_direct_schedules[0]["schedule_id"],
        json!(schedule.to_string())
    );
    assert_eq!(bounded_direct_schedules[0]["enabled"], true);
    assert_eq!(
        bounded_direct["required_legacy_scopes"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    let bounded = read_conversion_ok(
        &f,
        execution,
        generation,
        "conversion",
        "usage-main",
        machine,
    )
    .await;
    assert_parity(
        &bounded,
        &bounded_direct,
        "conversion",
        "usage-main",
        machine,
    );
    assert_eq!(bounded["value_complete"], true);
    assert_eq!(bounded["value"]["incomplete"], json!([]));
    assert_eq!(bounded["value"]["affected"]["chats"]["count"], 10);
    assert_eq!(
        bounded["value"]["affected"]["chats"]["by_harness"],
        json!([{"harness": "opencode", "count": 10}])
    );
    assert_eq!(bounded["value"]["affected"]["chats"]["complete"], true);
    assert_eq!(bounded["value"]["affected"]["rules"]["count"], 10);
    assert_eq!(
        bounded["value"]["affected"]["rules"]["by_harness"],
        json!([{"harness": "opencode", "count": 10}])
    );
    assert_eq!(
        bounded["value"]["affected"]["rules"]["by_group_kind"],
        json!([{"group_kind": "prefix", "count": 10}])
    );
    assert_eq!(bounded["value"]["affected"]["rules"]["complete"], true);
    assert_eq!(bounded["value"]["affected"]["schedules"]["count"], 1);
    assert_eq!(bounded["value"]["affected"]["schedules"]["enabled"], 1);
    assert_eq!(bounded["value"]["affected"]["schedules"]["disabled"], 0);
    assert_eq!(bounded["value"]["affected"]["complete"], true);
    assert_eq!(
        bounded["value"]["required_legacy_scopes"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    assert_eq!(bounded["value"]["required_legacy_scopes_complete"], true);
    assert_eq!(
        bounded["value"]["saved"]["required_legacy_scopes_count"],
        10
    );
    assert_eq!(bounded["value"]["proposed"]["affected_complete"], true);
    assert_no_markers(&bounded.to_string(), &bounded_markers);
    assert_eq!(side_effects(&f).await, bounded_before);

    let stale_before = side_effects(&f).await;
    assert_eq!(
        sqlx::query(
            "update go_usage_snapshots
                set hub_started_at=hub_started_at - interval '10 minutes'
              where owner_id=$1 and account='usage-main'",
        )
        .bind(owner)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let stale_direct = direct_preview(&f, "conversion", "usage-main", machine).await;
    assert_eq!(stale_direct["status"], "stale", "{stale_direct}");
    let stale = read_conversion_ok(
        &f,
        execution,
        generation,
        "conversion",
        "usage-main",
        machine,
    )
    .await;
    assert_parity(&stale, &stale_direct, "conversion", "usage-main", machine);
    assert!(blocker_codes_from_settings(&stale).contains("snapshot_stale"));
    assert_eq!(stale["value"]["pending_work"], "unknown");
    assert_eq!(side_effects(&f).await, stale_before);

    let other = machines::add(&f.pool, owner, "synthetic-other")
        .await
        .unwrap();
    assert_eq!(
        sqlx::query(
            "insert into go_profile_sources
               (machine_id,account,profile_id,binding_revision,source_state,account_revision,
                connection_id,restore_generation,reported_at)
             values($1,'usage-main',$2,$3,'ready',1,$4,$5,clock_timestamp())",
        )
        .bind(other.machine_id)
        .bind(Uuid::now_v7())
        .bind(Uuid::now_v7())
        .bind(Uuid::now_v7())
        .bind(f.scope().restore)
        .execute(&f.pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );
    let conflict_before = side_effects(&f).await;
    let conflict_direct = direct_preview(&f, "conversion", "usage-main", machine).await;
    let conflict = read_conversion_ok(
        &f,
        execution,
        generation,
        "conversion",
        "usage-main",
        machine,
    )
    .await;
    assert_parity(
        &conflict,
        &conflict_direct,
        "conversion",
        "usage-main",
        machine,
    );
    assert!(blocker_codes_from_settings(&conflict).contains("source_conflict"));
    assert_eq!(conflict["value"]["status"], "conflicted");
    assert_eq!(side_effects(&f).await, conflict_before);
}

type RecoverySnapshotRow = (
    i64,
    Option<String>,
    Option<i64>,
    Option<Uuid>,
    Option<Uuid>,
    i64,
    chrono::DateTime<Utc>,
    chrono::DateTime<Utc>,
);

type RecoveryTrialIdentityRow = (
    Uuid,
    Uuid,
    Uuid,
    Uuid,
    Uuid,
    Option<String>,
    Option<i64>,
    Option<Uuid>,
    Option<Uuid>,
);

type RecoveryPollStateRow = (
    i64,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    i64,
    Option<i64>,
    Option<String>,
);

#[tokio::test]
async fn go_conversion_read_recovery_matches_direct_preview_and_explains_limits() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down) = conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;

    let missing_direct = direct_preview(&f, "recovery", "usage-pi", machine).await;
    let missing =
        read_conversion_ok(&f, execution, generation, "recovery", "usage-pi", machine).await;
    assert_parity(&missing, &missing_direct, "recovery", "usage-pi", machine);
    assert!(blocker_codes_from_settings(&missing).contains("snapshot_missing"));
    assert_eq!(missing["value"]["recovery"]["evidence_ready"], false);
    assert_eq!(missing["value"]["pending_work"], "unknown");
    assert_eq!(missing["value"]["saved"]["lifecycle"], "none");
    assert!(
        missing["value"]["saved"]["polling_machine_id"].is_null(),
        "{missing}"
    );
    assert_eq!(
        missing["value"]["recovery"]["subscription_continuity"]["confirmed"],
        false
    );

    let first_at = f.now().await;
    let first = f.reading_at("usage-pi", first_at, first_at).await;
    let second_at = f.now().await;
    let second = f.reading_at("usage-pi", second_at, second_at).await;
    let third_at = f.now().await;
    let third = f.reading_at("usage-pi", third_at, third_at).await;
    assert_eq!(first.attempt, 1);
    assert_eq!(second.attempt, 2);
    assert_eq!(third.attempt, 3);
    assert_eq!(first.completion_boundary, 0);
    assert_eq!(second.completion_boundary, 0);
    assert_eq!(third.completion_boundary, 0);
    for snapshot in [&first, &second] {
        assert_eq!(snapshot.machine_id, third.machine_id);
        assert_eq!(snapshot.profile_id, third.profile_id);
        assert_eq!(snapshot.binding_revision, third.binding_revision);
        assert_eq!(snapshot.connection_id, third.connection_id);
        assert_eq!(snapshot.restore_generation, third.restore_generation);
    }

    let lifecycle_insert = sqlx::query(
        "insert into quota_pair_lifecycle(owner_id,provider,account,mode,origin)
         values($1,'opencode','usage-pi','legacy','fresh')",
    )
    .bind(owner)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_insert.rows_affected(), 1);
    let installed_on: chrono::DateTime<Utc> = sqlx::query_scalar(
        "select installed_on from _sqlx_migrations where version=215 and success",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let old = installed_on - TimeDelta::seconds(2);
    let lifecycle_update = sqlx::query(
        "update quota_pair_lifecycle set updated_at=$2
          where owner_id=$1 and provider='opencode' and account='usage-pi'",
    )
    .bind(owner)
    .bind(old)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_update.rows_affected(), 1);

    let historical_first = old - TimeDelta::minutes(10);
    let historical_second = old - TimeDelta::minutes(5);
    assert!(historical_first < historical_second);
    assert!(historical_second < old);
    assert!(historical_second < installed_on);
    for (attempt, historical_at) in [(1_i64, historical_first), (2_i64, historical_second)] {
        let normalized = sqlx::query(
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
        assert_eq!(normalized.rows_affected(), 1);
    }

    let snapshots: Vec<RecoverySnapshotRow> = sqlx::query_as(
        "select attempt, poll_kind, source_revision, activation_epoch, confirmation_id,
                completion_boundary, hub_started_at, hub_received_at
           from go_usage_snapshots
          where owner_id=$1 and provider='opencode' and account='usage-pi'
          order by attempt",
    )
    .bind(owner)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(snapshots.len(), 3);
    for (index, historical_at) in [(0_usize, historical_first), (1_usize, historical_second)] {
        let row = &snapshots[index];
        assert_eq!(row.0, i64::try_from(index + 1).unwrap());
        assert_eq!(row.1, None);
        assert_eq!(row.2, None);
        assert_eq!(row.3, None);
        assert_eq!(row.4, None);
        assert_eq!(row.5, 0);
        assert_eq!(row.6, historical_at);
        assert_eq!(row.7, historical_at);
        assert!(row.0 < snapshots[2].0);
    }
    let trial = &snapshots[2];
    assert_eq!(trial.0, i64::try_from(third.attempt).unwrap());
    assert_eq!(trial.1.as_deref(), Some("trial"));
    assert_eq!(trial.2, Some(1));
    assert_eq!(trial.3, None);
    assert_eq!(trial.4, None);
    assert_eq!(trial.5, 0);
    assert!(trial.6 > old);
    assert!(trial.6 <= f.now().await);
    assert_eq!(trial.6, third.hub_started_at);
    assert_eq!(trial.7, third.hub_received_at);

    let trial_identity: RecoveryTrialIdentityRow = sqlx::query_as(
        "select source_machine_id, profile_id, binding_revision, connection_id,
                restore_generation, poll_kind, source_revision, activation_epoch,
                confirmation_id
           from go_usage_snapshots
          where owner_id=$1 and provider='opencode' and account='usage-pi' and attempt=$2",
    )
    .bind(owner)
    .bind(i64::try_from(third.attempt).unwrap())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(trial_identity.0, third.machine_id);
    assert_eq!(trial_identity.1, third.profile_id);
    assert_eq!(trial_identity.2, third.binding_revision);
    assert_eq!(trial_identity.3, third.connection_id);
    assert_eq!(trial_identity.4, third.restore_generation);
    assert_eq!(trial_identity.5.as_deref(), Some("trial"));
    assert_eq!(trial_identity.6, Some(1));
    assert_eq!(trial_identity.7, None);
    assert_eq!(trial_identity.8, None);

    let poll_state: RecoveryPollStateRow = sqlx::query_as(
        "select latest_attempt, last_success_attempt, attempt_provenance_attempt,
                attempt_poll_kind, attempt_source_revision, completion_seq,
                last_failure_attempt, hard_failure_code
           from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='usage-pi'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(poll_state.0, 3);
    assert_eq!(poll_state.1, Some(3));
    assert_eq!(poll_state.2, Some(3));
    assert_eq!(poll_state.3.as_deref(), Some("trial"));
    assert_eq!(poll_state.4, Some(1));
    assert_eq!(poll_state.5, 0);
    assert_eq!(poll_state.6, None);
    assert_eq!(poll_state.7, None);

    let lifecycle_mode: (String, Option<Uuid>) = sqlx::query_as(
        "select mode, polling_machine_id from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account='usage-pi'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_mode.0, "legacy");
    assert_eq!(lifecycle_mode.1, None);
    let paid_rows: i64 = sqlx::query_scalar(
        "select count(*) from go_completed_paid_workload
          where owner_id=$1 and account='usage-pi'",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(paid_rows, 0);

    let before = side_effects(&f).await;
    let direct = direct_preview(&f, "recovery", "usage-pi", machine).await;
    assert_eq!(direct["status"], "ready", "{direct}");
    assert_eq!(direct["expected"]["snapshot_attempt"], json!(3));
    let read = read_conversion_ok(&f, execution, generation, "recovery", "usage-pi", machine).await;
    assert_parity(&read, &direct, "recovery", "usage-pi", machine);
    assert_eq!(read["value"]["status"], "ready");
    assert_eq!(read["value"]["saved"]["lifecycle"], "legacy");
    assert!(
        read["value"]["saved"]["polling_machine_id"].is_null(),
        "{read}"
    );
    assert_eq!(read["value"]["proposed"]["effect"], "recover_unused_pair");
    assert_eq!(read["value"]["recovery"]["evidence_ready"], true);
    assert_eq!(
        read["value"]["recovery"]["subscription_continuity"],
        json!({"confirmed": false, "owner_only": true, "available_via_mcp": false})
    );
    assert_eq!(read["value"]["recovery"]["history"], "retained");
    assert_eq!(read["value"]["recovery"]["prohibitions"], "retained");
    assert_eq!(read["value"]["recovery"]["permissions"], "reset");
    let steps = read["value"]["recovery"]["future_steps"]
        .as_array()
        .expect("recovery future steps");
    for code in [
        "owner_confirm_subscription_continuity",
        "separate_legacy_retirement_after_machine_checks",
        "named_measurement",
        "explicit_native_pair_approval_without_auto_or_delegates",
        "fresh_measurement_before_paid_use",
    ] {
        assert!(
            steps.iter().any(|step| step["code"] == code),
            "{code}: {steps:?}"
        );
    }
    assert!(steps.iter().all(|step| step["performed"] == false));
    for step in steps {
        if matches!(
            step["code"].as_str(),
            Some(
                "owner_confirm_subscription_continuity"
                    | "separate_legacy_retirement_after_machine_checks"
            )
        ) {
            assert_eq!(step["available_via_mcp"], false);
        }
    }
    let markers = direct_markers(&f, &direct, &[]);
    assert_no_markers(&read.to_string(), &markers);
    assert!(read["value"].get("preview_id").is_none());
    assert!(read["value"].get("confirmation_id").is_none());
    assert!(read["value"].get("expected").is_none());
    assert_eq!(read["value"]["pending_work"], "unknown");
    assert_eq!(side_effects(&f).await, before);

    let contradictory_before = side_effects(&f).await;
    let corrupted = sqlx::query(
        "update go_usage_snapshots
            set binding_revision=$2
          where owner_id=$1 and provider='opencode' and account='usage-pi'
            and attempt=1",
    )
    .bind(owner)
    .bind(Uuid::now_v7())
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(corrupted.rows_affected(), 1);
    let contradictory_direct = direct_preview(&f, "recovery", "usage-pi", machine).await;
    let contradictory =
        read_conversion_ok(&f, execution, generation, "recovery", "usage-pi", machine).await;
    assert_parity(
        &contradictory,
        &contradictory_direct,
        "recovery",
        "usage-pi",
        machine,
    );
    assert!(blocker_codes_from_settings(&contradictory).contains("recovery_history_conflict"));
    assert_eq!(contradictory["value"]["recovery"]["evidence_ready"], false);
    assert_eq!(side_effects(&f).await, contradictory_before);

    let deleted = sqlx::query(
        "delete from go_usage_snapshots
          where owner_id=$1 and provider='opencode' and account='usage-pi'
            and attempt in (1,2)",
    )
    .bind(owner)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(deleted.rows_affected(), 2);
    let blocked_before = side_effects(&f).await;
    let blocked_direct = direct_preview(&f, "recovery", "usage-pi", machine).await;
    let blocked =
        read_conversion_ok(&f, execution, generation, "recovery", "usage-pi", machine).await;
    assert_parity(&blocked, &blocked_direct, "recovery", "usage-pi", machine);
    assert!(blocker_codes_from_settings(&blocked).contains("recovery_history_missing"));
    assert_eq!(blocked["value"]["recovery"]["evidence_ready"], false);
    assert_eq!(side_effects(&f).await, blocked_before);
}

#[tokio::test]
async fn go_conversion_read_saved_lifecycle_is_owner_scoped_and_distinct_from_target() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down) = conversion_fixture(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    let _ = f.reading_at("usage-main", now, now).await;
    let other = machines::add(&f.pool, owner, "synthetic-saved")
        .await
        .unwrap();
    let confirmation = Uuid::now_v7();
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
            polling_machine_id)
         values($1,'opencode','usage-main','named','fresh',clock_timestamp(),$2,$3)",
    )
    .bind(owner)
    .bind(confirmation)
    .bind(other.machine_id)
    .execute(&f.pool)
    .await
    .unwrap();

    let before = side_effects(&f).await;
    let direct = direct_preview(&f, "fresh", "usage-main", machine).await;
    assert_eq!(direct["status"], "conflicted", "{direct}");
    assert!(blocker_codes_from_direct(&direct).contains("already_named"));
    let read = read_conversion_ok(&f, execution, generation, "fresh", "usage-main", machine).await;
    assert_parity(&read, &direct, "fresh", "usage-main", machine);
    assert_eq!(read["value"]["status"], "conflicted");
    assert!(blocker_codes_from_settings(&read).contains("already_named"));
    assert_eq!(read["value"]["saved"]["lifecycle"], "named");
    assert_eq!(
        read["value"]["saved"]["polling_machine_id"],
        other.machine_id.to_string()
    );
    assert_eq!(
        read["value"]["target"]["polling_machine_id"],
        machine.to_string()
    );
    assert_eq!(read["value"]["saved"]["account"], "usage-main");
    let markers = direct_markers(&f, &direct, &[confirmation.to_string()]);
    assert_no_markers(&read.to_string(), &markers);
    assert_eq!(side_effects(&f).await, before);

    let foreign = testkit::seed(&f.pool).await;
    sqlx::query(
        "update quota_pair_lifecycle set polling_machine_id=$2
          where owner_id=$1 and provider='opencode' and account='usage-main'",
    )
    .bind(owner)
    .bind(foreign.machine_id)
    .execute(&f.pool)
    .await
    .unwrap();
    let foreign_before = side_effects(&f).await;
    let foreign_direct = direct_preview(&f, "fresh", "usage-main", machine).await;
    assert_eq!(foreign_direct["status"], "conflicted", "{foreign_direct}");
    let foreign_read =
        read_conversion_ok(&f, execution, generation, "fresh", "usage-main", machine).await;
    assert_parity(
        &foreign_read,
        &foreign_direct,
        "fresh",
        "usage-main",
        machine,
    );
    assert_eq!(foreign_read["value"]["saved"]["lifecycle"], "named");
    assert_eq!(
        foreign_read["value"]["target"]["polling_machine_id"],
        machine.to_string()
    );
    assert!(
        foreign_read["value"]["saved"]["polling_machine_id"].is_null(),
        "{foreign_read}"
    );
    let foreign_text = foreign_read.to_string();
    assert!(!foreign_text.contains(&foreign.machine_id.to_string()));
    assert!(!foreign_text.contains(&foreign.owner_id.to_string()));
    assert_no_markers(
        &foreign_text,
        &direct_markers(&f, &foreign_direct, &[confirmation.to_string()]),
    );
    assert_eq!(side_effects(&f).await, foreign_before);

    let unowned = Uuid::now_v7();
    sqlx::query(
        "update quota_pair_lifecycle set polling_machine_id=$2
          where owner_id=$1 and provider='opencode' and account='usage-main'",
    )
    .bind(owner)
    .bind(unowned)
    .execute(&f.pool)
    .await
    .unwrap();
    let unowned_before = side_effects(&f).await;
    let unowned_direct = direct_preview(&f, "fresh", "usage-main", machine).await;
    assert_eq!(unowned_direct["status"], "conflicted", "{unowned_direct}");
    let unowned_read =
        read_conversion_ok(&f, execution, generation, "fresh", "usage-main", machine).await;
    assert_parity(
        &unowned_read,
        &unowned_direct,
        "fresh",
        "usage-main",
        machine,
    );
    assert_eq!(unowned_read["value"]["saved"]["lifecycle"], "named");
    assert_eq!(
        unowned_read["value"]["target"]["polling_machine_id"],
        machine.to_string()
    );
    assert!(
        unowned_read["value"]["saved"]["polling_machine_id"].is_null(),
        "{unowned_read}"
    );
    let unowned_text = unowned_read.to_string();
    assert!(!unowned_text.contains(&unowned.to_string()));
    assert!(!unowned_text.contains(&foreign.machine_id.to_string()));
    assert!(!unowned_text.contains(&foreign.owner_id.to_string()));
    assert_eq!(side_effects(&f).await, unowned_before);
}

#[tokio::test]
async fn go_conversion_read_rejects_forged_scopes_contexts_and_proposals() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down) = conversion_fixture_with_session_tools(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (root_conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let before = side_effects(&f).await;
    let valid = selector_body("fresh", "usage-pi", machine);
    let catalog_response = call_tool(&f, execution, generation, "settings.read", &json!({})).await;
    assert_eq!(
        catalog_response.error_code, "",
        "{}",
        catalog_response.error_message
    );
    let catalog: Value = serde_json::from_str(&catalog_response.result_json).unwrap();
    let reference = catalog["references"]
        .as_array()
        .expect("catalog references")
        .iter()
        .find(|item| item["id"] == "go_conversion")
        .expect("go_conversion catalog reference");
    assert_eq!(reference["actions"], json!(["read"]));
    assert_eq!(reference["read_rpc"], "settings.read");
    assert!(reference.get("propose_rpc").is_none());
    assert_eq!(side_effects(&f).await, before);

    for forged in [
        json!({"setting":"go_conversion"}),
        json!({"setting":"go_conversion","go_conversion":{"kind":"fresh","account":"usage-pi"}}),
        json!({"setting":"go_conversion","go_conversion":{"kind":"fresh","polling_machine_id":machine}}),
        json!({"setting":"go_conversion","go_conversion":{"account":"usage-pi","polling_machine_id":machine}}),
        json!({"setting":"go_conversion","go_conversion":{"kind":"fresh","account":"usage-pi","polling_machine_id":"not-a-uuid"}}),
        json!({"setting":"go_conversion","go_conversion":{"kind":"copy","account":"usage-pi","polling_machine_id":machine}}),
        json!({"setting":"go_conversion","go_conversion":{"kind":"fresh","account":"Bad Account","polling_machine_id":machine}}),
        json!({"setting":"go_conversion","go_conversion":{"kind":"fresh","account":"usage-pi","polling_machine_id":"00000000-0000-0000-0000-000000000000"}}),
        {
            let mut value = valid.clone();
            value["go_conversion"]["legacy_scopes"] = json!([]);
            value
        },
        {
            let mut value = valid.clone();
            value["go_conversion"]["proof"] = json!("secret");
            value
        },
        {
            let mut value = valid.clone();
            value["go_conversion"]["confirmation_id"] = json!(Uuid::now_v7());
            value
        },
        {
            let mut value = valid.clone();
            value["go_conversion"]["same_subscription"] = json!(true);
            value
        },
        {
            let mut value = valid.clone();
            value["go_conversion"]["expected"] = json!({});
            value
        },
        {
            let mut value = valid.clone();
            value["go_conversion"]["extra"] = json!(true);
            value
        },
        {
            let mut value = valid.clone();
            value["go_account"] = json!("usage-pi");
            value
        },
        {
            let mut value = valid.clone();
            value["go_pair"] = json!({
                "machine_id": machine.to_string(), "harness":"opencode",
                "profile":MAIN.0, "usage_source":MAIN.1
            });
            value
        },
        {
            let mut value = valid.clone();
            value["go_action"] = json!("grant");
            value
        },
        {
            let mut value = valid.clone();
            value["limit"] = json!(1);
            value
        },
        {
            let mut value = valid.clone();
            value["cursor"] = json!("cursor");
            value
        },
        json!({"setting":"hibernate","go_conversion":valid["go_conversion"].clone()}),
        {
            let mut value = valid.clone();
            value["setting"] = json!("go_profiles");
            value
        },
        {
            let mut value = valid.clone();
            value["setting"] = json!("go_native_pair");
            value
        },
        {
            let mut value = valid.clone();
            value["go_conversion"]["polling_machine_id"] = json!(Uuid::now_v7());
            value
        },
    ] {
        let response = call_tool(&f, execution, generation, "settings.read", &forged).await;
        assert_eq!(response.error_code, "invalid_arguments", "{forged}");
        assert!(!response.error_message.contains(&owner.to_string()));
    }
    let foreign = testkit::seed(&f.pool).await;
    let forged_foreign = selector_body("fresh", "usage-pi", foreign.machine_id);
    let response = call_tool(&f, execution, generation, "settings.read", &forged_foreign).await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(
        !response
            .error_message
            .contains(&foreign.owner_id.to_string())
    );
    assert_eq!(side_effects(&f).await, before);

    let context = ToolContext {
        pool: f.pool.clone(),
        config: std::sync::Arc::new(SessionToolsConfig::default()),
        memory: std::sync::Arc::new(MemoryConfig::default()),
        limits: std::sync::Arc::new(LimitsConfig::default()),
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
        shutdown: tokio_util::sync::CancellationToken::new(),
    };
    let caller = canterlot_hub::session_tools::Caller {
        owner_id: owner,
        conversation_id: root_conversation,
        execution_id: execution,
        machine_id: machine,
        call_id: Uuid::now_v7(),
    };
    let error =
        canterlot_hub::session_tools::call(&context, &caller, "settings.read", valid.clone())
            .await
            .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::CapabilityMissing);
    let error = canterlot_hub::session_tools::call(
        &context,
        &caller,
        "settings.propose",
        json!({
            "setting":"go_conversion",
            "after":{"action":"confirm"},
            "reason":"synthetic",
            "base_revision":0,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArguments);
    assert!(error.message.contains("read-only"));

    let (delegate_conversation, delegate_execution, delegate_generation) =
        reader(&f, owner, "ask", Some(root_conversation)).await;
    observe_started_delegated_execution(
        &mut f,
        delegate_conversation,
        delegate_execution,
        delegate_generation,
    )
    .await;
    let delegate = read_conversion(
        &f,
        delegate_execution,
        delegate_generation,
        "fresh",
        "usage-pi",
        machine,
    )
    .await;
    assert_eq!(delegate.error_code, "read_only_session");
    assert!(!delegate.error_message.contains("usage-pi"));
    let (_, read_only_execution, read_only_generation) = reader(&f, owner, "read_only", None).await;
    let read_only = read_conversion(
        &f,
        read_only_execution,
        read_only_generation,
        "fresh",
        "usage-pi",
        machine,
    )
    .await;
    assert_eq!(read_only.error_code, "read_only_session");
    assert!(!read_only.error_message.contains("usage-pi"));

    let refused = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &json!({
            "setting":"go_conversion",
            "after": valid["go_conversion"],
            "reason":"synthetic owner confirmation",
            "base_revision":0,
            "read_proof":"opaque",
        }),
    )
    .await;
    assert_eq!(refused.error_code, "invalid_arguments");
    assert!(refused.error_message.contains("read-only"));
    let refused_extra = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &json!({
            "setting":"go_conversion",
            "after":{"action":"confirm"},
            "reason":"synthetic owner confirmation",
            "base_revision":0,
            "go_conversion":valid["go_conversion"],
        }),
    )
    .await;
    assert_eq!(refused_extra.error_code, "invalid_arguments");
    assert_eq!(side_effects(&f).await, before);
}

#[tokio::test]
async fn go_conversion_read_fails_closed_for_disabled_native_recovery() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (_, execution, generation) = reader(&f, owner, "ask", None).await;
    let now = f.now().await;
    f.reading_at("usage-pi", now, now).await;
    let before = side_effects(&f).await;
    let response =
        read_conversion(&f, execution, generation, "recovery", "usage-pi", machine).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let read: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_ne!(read["value"]["status"], "ready");
    assert!(blocker_codes_from_settings(&read).contains("catalog_missing"));
    assert!(read["read_proof"].is_null());
    assert_eq!(read["value"]["recovery"]["evidence_ready"], false);
    assert_eq!(
        read["value"]["recovery"]["subscription_continuity"]["confirmed"],
        false
    );
    assert_eq!(side_effects(&f).await, before);
}
