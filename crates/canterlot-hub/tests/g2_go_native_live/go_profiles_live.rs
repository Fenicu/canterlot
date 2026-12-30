//! Аутентифицированное чтение `go_profiles` через настоящий AgentCall:
//! живой контекст Go, сохранённые права, варианты выбора и границы.

use std::sync::Arc;
use std::time::Duration;

use canterlot_hub::{
    config::{LimitsConfig, MemoryConfig, SessionToolsConfig},
    executions,
    session_tools::{self, Caller, ToolContext},
    testkit,
};
use canterlot_proto::worker::v1::worker_data_client::WorkerDataClient;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tonic::{
    Request,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

use super::*;

const CHOICE_STATUSES: [&str; 6] = [
    "unsupported",
    "source_unavailable",
    "unapproved",
    "awaiting_measurement",
    "measured",
    "known_free",
];

fn live_catalog() -> pb::GoNativeCatalog {
    let mut native = resolution_catalog();
    native.entries[0]
        .models
        .push(model("opencode-go/beam-free", &["low"], "low"));
    native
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

async fn read_account(f: &Fixture, execution: Uuid, generation: i64, account: &str) -> Value {
    let answer = read_ok(
        f,
        execution,
        generation,
        json!({"setting": "go_profiles", "go_account": account}),
    )
    .await;
    detail_of(&answer, account).clone()
}

fn detail_of<'a>(answer: &'a Value, account: &str) -> &'a Value {
    let value = &answer["value"];
    if let Some(row) = value.get("account") {
        assert_eq!(row["account"], account);
        return row;
    }
    panic!("missing detail account for {account}: {answer}");
}

fn profile_of<'a>(account: &'a Value, name: &str) -> &'a Value {
    account["profiles"]
        .as_array()
        .expect("profiles")
        .iter()
        .find(|profile| profile["profile"] == name)
        .unwrap_or_else(|| panic!("missing profile {name}: {account}"))
}

fn assert_choice_schema(choice: &Value) {
    assert_eq!(choice["known"], true, "{choice}");
    assert_eq!(choice["reason"], Value::Null, "{choice}");
    for status in CHOICE_STATUSES {
        assert!(
            choice["entries"][status].is_u64(),
            "missing entries.{status}: {choice}"
        );
        assert!(
            choice["models"][status].is_u64(),
            "missing models.{status}: {choice}"
        );
    }
    assert!(choice["entries_total"].is_u64(), "{choice}");
    assert!(choice["models_total"].is_u64(), "{choice}");
}

fn choice_pair(choice: &Value, status: &str) -> (u64, u64) {
    (
        choice["entries"][status].as_u64().unwrap(),
        choice["models"][status].as_u64().unwrap(),
    )
}

fn generic_context(f: &Fixture) -> ToolContext {
    ToolContext {
        pool: f.pool.clone(),
        config: Arc::new(SessionToolsConfig::default()),
        memory: Arc::new(MemoryConfig::default()),
        limits: Arc::new(LimitsConfig::default()),
        settle: Default::default(),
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

#[tokio::test]
async fn go_profiles_live_authenticated_read_reports_preview_choices_and_privacy() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down) =
        Fixture::with_start_data_session_tools(pool, live_catalog()).await;
    activate(&f).await;
    let (root_conversation, root_execution, root_generation) =
        reader(&f, f.scope().owner, "ask", None).await;

    let answer = read_ok(
        &f,
        root_execution,
        root_generation,
        json!({"setting": "go_profiles", "go_account": MAIN.1}),
    )
    .await;
    assert_eq!(
        answer["value"]["native_live"],
        json!({"known": true, "reason": null})
    );
    let main = detail_of(&answer, MAIN.1);
    assert_eq!(
        main["paid_readiness"],
        json!({"known": false, "reason": "paid_readiness_not_established"})
    );
    let main_profile = profile_of(main, MAIN.0);
    assert_eq!(main_profile["native_grants"]["approved"], false);
    assert_eq!(
        main_profile["native_grants"]["live"],
        json!({"known": true, "reason": null})
    );
    assert_eq!(
        main_profile["live"],
        json!({"known": true, "preview_available": true, "reason": null})
    );
    assert_choice_schema(&main["choice_status"]);
    assert_eq!(choice_pair(&main["choice_status"], "unapproved"), (3, 2));
    assert_eq!(choice_pair(&main["choice_status"], "known_free"), (0, 0));
    assert_eq!(main["choice_status"]["entries_total"], 3);
    assert_eq!(main["choice_status"]["models_total"], 2);

    let pi = read_account(&f, root_execution, root_generation, PI.1).await;
    let pi_profile = profile_of(&pi, PI.0);
    assert_eq!(
        pi_profile["live"],
        json!({
            "known": true,
            "preview_available": false,
            "reason": "pair_not_activated"
        })
    );
    assert_eq!(pi_profile["native_grants"]["approved"], false);
    assert_choice_schema(&pi["choice_status"]);
    assert_eq!(choice_pair(&pi["choice_status"], "unapproved"), (2, 1));

    let unready = read_account(&f, root_execution, root_generation, "usage-unready").await;
    let unready_profile = profile_of(&unready, "native-unready");
    assert_eq!(unready_profile["state"], "uncertain");
    assert_eq!(
        unready_profile["live"],
        json!({
            "known": false,
            "preview_available": null,
            "reason": "profile_state_uncertain"
        })
    );
    assert_choice_schema(&unready["choice_status"]);
    assert_eq!(unready["choice_status"]["entries_total"], 0);
    assert_eq!(unready["choice_status"]["models_total"], 0);

    let changed = read_account(&f, root_execution, root_generation, "usage-changed").await;
    assert_eq!(changed["profiles"], json!([]));
    assert_choice_schema(&changed["choice_status"]);
    assert_eq!(
        choice_pair(&changed["choice_status"], "source_unavailable"),
        (1, 1)
    );
    assert_eq!(changed["choice_status"]["entries_total"], 1);
    assert_eq!(changed["choice_status"]["models_total"], 1);

    let receipt = f.approve(MAIN.0).await;
    let approved = read_account(&f, root_execution, root_generation, MAIN.1).await;
    let approved_profile = profile_of(&approved, MAIN.0);
    assert_eq!(approved_profile["native_grants"]["approved"], true);
    assert_eq!(
        approved_profile["live"],
        json!({"known": true, "preview_available": true, "reason": null})
    );
    assert_choice_schema(&approved["choice_status"]);
    assert_eq!(
        choice_pair(&approved["choice_status"], "awaiting_measurement"),
        (2, 1)
    );
    assert_eq!(
        choice_pair(&approved["choice_status"], "known_free"),
        (1, 1)
    );
    assert_eq!(
        choice_pair(&approved["choice_status"], "unapproved"),
        (0, 0)
    );
    assert_eq!(
        approved["paid_readiness"],
        json!({"known": false, "reason": "paid_readiness_not_established"})
    );

    reading_now(&f).await;
    let measured_answer = read_ok(
        &f,
        root_execution,
        root_generation,
        json!({"setting": "go_profiles", "go_account": MAIN.1}),
    )
    .await;
    let measured = detail_of(&measured_answer, MAIN.1);
    assert_choice_schema(&measured["choice_status"]);
    assert_eq!(choice_pair(&measured["choice_status"], "measured"), (2, 1));
    assert_eq!(
        choice_pair(&measured["choice_status"], "known_free"),
        (1, 1)
    );
    assert_eq!(
        choice_pair(&measured["choice_status"], "awaiting_measurement"),
        (0, 0)
    );
    assert_eq!(measured["choice_status"]["entries_total"], 3);
    assert_eq!(measured["choice_status"]["models_total"], 2);
    assert_eq!(
        measured["paid_readiness"],
        json!({"known": false, "reason": "paid_readiness_not_established"})
    );

    let (delegate_conversation, delegate_execution, delegate_generation) =
        reader(&f, f.scope().owner, "ask", Some(root_conversation)).await;
    let _ = observe_started_delegated_execution(
        &mut f,
        delegate_conversation,
        delegate_execution,
        delegate_generation,
    )
    .await;
    let delegate = call_tool(
        &f,
        delegate_execution,
        delegate_generation,
        "settings.read",
        &json!({"setting": "go_profiles", "go_account": MAIN.1}),
    )
    .await;
    assert_eq!(delegate.error_code, "read_only_session");
    assert!(!delegate.result_json.contains(MAIN.1));
    assert!(!delegate.error_message.contains(MAIN.1));

    let (_, read_only_execution, read_only_generation) =
        reader(&f, f.scope().owner, "read_only", None).await;
    let read_only = call_tool(
        &f,
        read_only_execution,
        read_only_generation,
        "settings.read",
        &json!({"setting": "go_profiles", "go_account": MAIN.1}),
    )
    .await;
    assert_eq!(read_only.error_code, "read_only_session");
    assert!(!read_only.result_json.contains(MAIN.1));
    assert!(!read_only.error_message.contains(MAIN.1));

    let text = measured_answer.to_string();
    let scope = f.scope();
    let mut private = vec![
        receipt.request_id.to_string(),
        scope.owner.to_string(),
        scope.control.to_string(),
        scope.restore.to_string(),
    ];
    for entry in live_catalog().entries {
        private.push(entry.native_profile_id);
        private.push(entry.native_revision);
    }
    for (_, profile_id, revision) in source_pins() {
        private.push(profile_id.to_string());
        private.push(revision.to_string());
    }
    for secret in private {
        assert!(!text.contains(&secret), "response leaked {secret}: {text}");
    }
}

#[tokio::test]
async fn go_profiles_live_disabled_gate_is_explicitly_unknown() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let answer = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_profiles", "go_account": MAIN.1}),
    )
    .await;
    assert_eq!(
        answer["value"]["native_live"],
        json!({"known": false, "reason": "gate_disabled"})
    );
    let main = detail_of(&answer, MAIN.1);
    assert_eq!(
        main["paid_readiness"],
        json!({"known": false, "reason": "gate_disabled"})
    );
    let profile = profile_of(main, MAIN.0);
    assert_eq!(
        profile["live"],
        json!({
            "known": false,
            "preview_available": null,
            "reason": "gate_disabled"
        })
    );
    assert_eq!(
        profile["native_grants"]["live"],
        json!({"known": false, "reason": "gate_disabled"})
    );
    assert_eq!(
        main["choice_status"],
        json!({"known": false, "reason": "gate_disabled"})
    );
}

#[tokio::test]
async fn go_profiles_live_restore_mismatch_is_never_success() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down) = Fixture::with_start_data(pool, catalog()).await;
    let new_restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(new_restore)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update go_native_pair_generations set restore_generation=$1")
        .bind(new_restore)
        .execute(&f.pool)
        .await
        .unwrap();
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let answer = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_profiles", "go_account": MAIN.1}),
    )
    .await;
    assert_eq!(
        answer["value"]["native_live"],
        json!({"known": false, "reason": "restore_mismatch"})
    );
    let main = detail_of(&answer, MAIN.1);
    assert_eq!(
        main["paid_readiness"],
        json!({"known": false, "reason": "restore_mismatch"})
    );
    let profile = profile_of(main, MAIN.0);
    assert_eq!(
        profile["live"],
        json!({
            "known": false,
            "preview_available": null,
            "reason": "restore_mismatch"
        })
    );
    assert_eq!(
        main["choice_status"],
        json!({"known": false, "reason": "restore_mismatch"})
    );
}

#[tokio::test]
async fn go_profiles_live_lost_catalog_keeps_saved_approval_but_no_live_evidence() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down) = Fixture::with_start_data(pool, catalog()).await;
    activate(&f).await;
    let receipt = f.approve(MAIN.0).await;
    reading_now(&f).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let before = read_account(&f, execution, generation, MAIN.1).await;
    assert_eq!(
        profile_of(&before, MAIN.0)["live"]["preview_available"],
        true
    );

    publish(
        &f.hub,
        &f.machine,
        &mut f.peer,
        report("lost-catalog", Some(declarations()), None),
    )
    .await;
    let after = read_account(&f, execution, generation, MAIN.1).await;
    let profile = profile_of(&after, MAIN.0);
    assert_eq!(profile["state"], "uncertain");
    assert_eq!(profile["native_grants"]["approved"], true);
    assert_eq!(
        profile["live"],
        json!({
            "known": false,
            "preview_available": null,
            "reason": "profile_state_uncertain"
        })
    );
    assert_eq!(
        after["choice_status"],
        json!({"known": false, "reason": "live_catalog_unavailable"})
    );
    assert!(!after.to_string().contains(&receipt.request_id.to_string()));
}

#[tokio::test]
async fn go_profiles_live_stale_connection_is_not_current() {
    let pool = testkit::db().await;
    let (f, _data_tx, _data_down) = Fixture::with_start_data(pool, catalog()).await;
    activate(&f).await;
    f.approve(MAIN.0).await;
    reading_now(&f).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let before = read_account(&f, execution, generation, MAIN.1).await;
    assert_eq!(
        profile_of(&before, MAIN.0)["live"]["preview_available"],
        true
    );

    f.hub
        .registry
        .expire_control_for_tests(f.machine.machine_id);
    let after = read_account(&f, execution, generation, MAIN.1).await;
    let profile = profile_of(&after, MAIN.0);
    assert_eq!(profile["native_grants"]["approved"], true);
    assert_eq!(
        profile["live"],
        json!({
            "known": false,
            "preview_available": null,
            "reason": "live_catalog_unavailable"
        })
    );
    assert_eq!(
        after["choice_status"],
        json!({"known": false, "reason": "live_catalog_unavailable"})
    );
}

#[tokio::test]
async fn go_profiles_live_paging_and_cursors_bind_live_context() {
    let pool = testkit::db().await;
    let (mut f, _data_tx, _data_down) = Fixture::with_start_data(pool, resolution_catalog()).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;

    let first = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_profiles", "limit": 1}),
    )
    .await;
    assert_eq!(
        first["value"]["native_live"],
        json!({"known": true, "reason": null})
    );
    assert_eq!(first["page"]["limit"], 1);
    assert_eq!(first["page"]["count"], 1);
    assert!(first["page"]["total"].as_u64().unwrap() >= 2);
    let live_cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let second = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_profiles", "limit": 1, "cursor": live_cursor}),
    )
    .await;
    assert_eq!(second["page"]["count"], 1);

    let context = generic_context(&f);
    let caller = generic_caller(&f, conversation, execution);
    let generic = session_tools::call(
        &context,
        &caller,
        "settings.read",
        json!({"setting": "go_profiles", "limit": 1}),
    )
    .await
    .unwrap();
    assert_eq!(
        generic["value"]["native_live"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );
    let generic_cursor = generic["next_cursor"].as_str().unwrap().to_owned();

    let mixed_live = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_profiles", "limit": 1, "cursor": generic_cursor}),
    )
    .await;
    assert_eq!(mixed_live.error_code, "invalid_arguments");
    assert!(mixed_live.error_message.contains("refresh_selection"));

    let mixed_generic = session_tools::call(
        &context,
        &caller,
        "settings.read",
        json!({"setting": "go_profiles", "limit": 1, "cursor": live_cursor}),
    )
    .await
    .unwrap_err();
    assert_eq!(mixed_generic.code.as_str(), "invalid_arguments");
    assert!(mixed_generic.message.contains("refresh_selection"));

    f.report("replacement", declarations(), resolution_catalog())
        .await;
    let stale_live = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_profiles", "limit": 1, "cursor": live_cursor}),
    )
    .await;
    assert_eq!(stale_live.error_code, "invalid_arguments");
    assert!(stale_live.error_message.contains("refresh_selection"));
}

async fn wait_data_detached(f: &Fixture) {
    tokio::time::timeout(WAIT, async {
        loop {
            if f.hub
                .registry
                .session_info(f.machine.machine_id)
                .is_none_or(|info| !info.data_attached)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("data detach observed");
}

#[tokio::test]
async fn go_profiles_live_data_detach_refuses_old_cursor_and_drops_measured_free() {
    let pool = testkit::db().await;
    let (f, data_tx, _data_down) = Fixture::with_start_data(pool, live_catalog()).await;
    activate(&f).await;
    f.approve(MAIN.0).await;
    reading_now(&f).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;

    let before = read_account(&f, execution, generation, MAIN.1).await;
    assert_eq!(choice_pair(&before["choice_status"], "measured"), (2, 1));
    assert_eq!(choice_pair(&before["choice_status"], "known_free"), (1, 1));
    let first = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_profiles", "limit": 1}),
    )
    .await;
    assert_eq!(
        first["value"]["accounts"][0]["account"].as_str(),
        Some("usage-changed")
    );
    let old_cursor = first["next_cursor"].as_str().unwrap().to_owned();

    drop(data_tx);
    wait_data_detached(&f).await;
    assert!(
        f.hub
            .registry
            .session_info(f.machine.machine_id)
            .is_some_and(|info| !info.data_attached)
    );

    let after = read_account(&f, execution, generation, MAIN.1).await;
    assert_eq!(
        profile_of(&after, MAIN.0)["live"],
        json!({"known": true, "preview_available": true, "reason": null})
    );
    assert_choice_schema(&after["choice_status"]);
    assert_eq!(choice_pair(&after["choice_status"], "measured"), (0, 0));
    assert_eq!(choice_pair(&after["choice_status"], "known_free"), (0, 0));
    assert_eq!(
        choice_pair(&after["choice_status"], "source_unavailable"),
        (3, 2)
    );
    assert_eq!(after["choice_status"]["entries_total"], 3);
    assert_eq!(after["choice_status"]["models_total"], 2);

    let stale = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_profiles", "limit": 1, "cursor": old_cursor}),
    )
    .await;
    assert_eq!(stale.error_code, "invalid_arguments");
    assert!(stale.error_message.contains("refresh_selection"));
}

#[tokio::test]
async fn go_profiles_live_data_detach_during_read_refuses_stale_positive_counts() {
    let pool = testkit::db().await;
    let (f, data_tx, _data_down) = Fixture::with_start_data(pool, live_catalog()).await;
    activate(&f).await;
    f.approve(MAIN.0).await;
    reading_now(&f).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;

    let mut lock_tx = f.pool.begin().await.unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock_tx)
        .await
        .unwrap();
    sqlx::query("lock table go_confirmed_source_pins in access exclusive mode")
        .execute(&mut *lock_tx)
        .await
        .unwrap();
    let args = json!({"setting": "go_profiles", "go_account": MAIN.1});
    let read = call_tool(&f, execution, generation, "settings.read", &args);
    let fixture = &f;
    let release = async move {
        tokio::time::timeout(WAIT, async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists(
                       select 1 from pg_locks l
                        where l.locktype='relation'
                          and l.relation='go_confirmed_source_pins'::regclass
                          and not l.granted
                          and $1 = any(pg_blocking_pids(l.pid)))",
                )
                .bind(holder)
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
                if waiting {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("read reaches snapshot boundary");
        drop(data_tx);
        wait_data_detached(fixture).await;
        lock_tx.rollback().await.unwrap();
    };
    let (response, ()) = tokio::join!(read, release);
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(response.error_message.contains("refresh_selection"));
    assert!(!response.result_json.contains("measured"));
}

#[tokio::test]
async fn go_profiles_live_choice_status_distinguishes_no_evidence_and_verified_zero() {
    let pool = testkit::db().await;
    let empty_catalog = canterlot_proto::go_native_catalog::empty_native_catalog();
    let (f, data_tx, _data_down) = Fixture::with_start_data(pool, empty_catalog).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    sqlx::query(
        "insert into go_account_permissions
           (owner_id,provider,account,auto_enabled,delegates_allowed,revision)
         values($1,'opencode','go-permissions-only',false,false,1)",
    )
    .bind(f.scope().owner)
    .execute(&f.pool)
    .await
    .unwrap();

    let no_evidence = read_account(&f, execution, generation, "go-permissions-only").await;
    assert_eq!(
        no_evidence["choice_status"],
        json!({"known": false, "reason": "choice_evidence_unavailable"})
    );

    let zero = read_account(&f, execution, generation, MAIN.1).await;
    assert_choice_schema(&zero["choice_status"]);
    assert_eq!(zero["choice_status"]["entries_total"], 0);
    assert_eq!(zero["choice_status"]["models_total"], 0);

    let first = read_ok(
        &f,
        execution,
        generation,
        json!({"setting": "go_profiles", "limit": 1}),
    )
    .await;
    let old_cursor = first["next_cursor"].as_str().unwrap().to_owned();
    drop(data_tx);
    wait_data_detached(&f).await;
    let stale = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_profiles", "limit": 1, "cursor": old_cursor}),
    )
    .await;
    assert_eq!(stale.error_code, "invalid_arguments");
    assert!(stale.error_message.contains("refresh_selection"));

    let zero_after = read_account(&f, execution, generation, MAIN.1).await;
    assert_choice_schema(&zero_after["choice_status"]);
    assert_eq!(zero_after["choice_status"]["entries_total"], 0);
    assert_eq!(zero_after["choice_status"]["models_total"], 0);
}
