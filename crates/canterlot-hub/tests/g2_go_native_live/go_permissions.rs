//! Управляемые права аккаунта Go через settings.read и settings.propose:
//! независимые переключатели, явное согласие владельца, влияние отзыва и
//! паритет с прямым путём PWA. Только синтетические данные.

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
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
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

async fn acquire_manual_scheduler(pool: &PgPool) -> Singleton {
    Singleton::acquire(&pool.connect_options(), "scheduler")
        .await
        .expect("scheduler singleton acquire")
        .expect("scheduler singleton must be free before spawning the test hub")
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

async fn read_ok(f: &Fixture, execution: Uuid, generation: i64, args: Value) -> Value {
    let response = call_tool(f, execution, generation, "settings.read", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    serde_json::from_str(&response.result_json).expect("settings.read json")
}

async fn read_permissions(f: &Fixture, execution: Uuid, generation: i64, account: &str) -> Value {
    read_ok(
        f,
        execution,
        generation,
        json!({"setting": "go_permissions", "go_account": account}),
    )
    .await
}

fn proposal(account: &str, after: Value, read: &Value, reason: &str, key: &str) -> Value {
    json!({
        "setting": "go_permissions",
        "go_account": account,
        "after": after,
        "reason": reason,
        "base_revision": read["revision"],
        "read_proof": read["read_proof"],
        "operation_key": key,
    })
}

fn pwa_client(f: &Fixture) -> TestClient {
    TestClient::in_process(router(f.hub.app().clone())).as_owner()
}

async fn decide_with_key(
    f: &Fixture,
    conversation: Uuid,
    request: Uuid,
    behavior: &str,
    key: &str,
) -> u16 {
    pwa_client(f)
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
    let key = format!("go-perm-{request}-{behavior}");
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

async fn permissions_row(f: &Fixture, account: &str) -> Option<(bool, bool, i64, i64, i64)> {
    sqlx::query_as(
        "select auto_enabled,delegates_allowed,revision,auto_epoch,delegate_epoch
           from go_account_permissions
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(f.scope().owner)
    .bind(account)
    .fetch_optional(&f.pool)
    .await
    .unwrap()
}

async fn pair_invalidated_events(f: &Fixture, account: &str) -> i64 {
    sqlx::query_scalar(
        "select count(*) from events
          where kind='limits_pair_invalidated' and payload->>'account'=$1",
    )
    .bind(account)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn add_approval(f: &Fixture, account: &str, state: &str, conversation: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    let decided = (state != "pending").then(Utc::now);
    let consumed = (state == "consumed").then(Utc::now);
    let consumed_conversation = (state == "consumed").then_some(conversation);
    sqlx::query(
        "insert into go_explicit_approvals
           (approval_id,owner_id,operation_key,requested_by_conversation_id,
            machine_id,harness,account,profile_id,binding_revision,account_revision,
            catalog_generation,model,pricing,state,requested_at,decided_at,
            consumed_at,consumed_conversation_id,updated_at)
         values($1,$2,$3,$4,$5,'opencode',$6,$7,$8,1,1,$9,'paid',$10,
                now(),$11,$12,$13,now())",
    )
    .bind(id)
    .bind(f.scope().owner)
    .bind(format!("approval-{id}"))
    .bind(conversation)
    .bind(f.machine.machine_id)
    .bind(account)
    .bind(Uuid::from_u128(101))
    .bind(Uuid::from_u128(102))
    .bind(MODEL)
    .bind(state)
    .bind(decided)
    .bind(consumed)
    .bind(consumed_conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    id
}

async fn native_facts(f: &Fixture) -> (String, Option<Uuid>, Option<Uuid>, Option<Uuid>) {
    sqlx::query_as(
        "select state,delegation_grant_id,owner_auto_grant_id,delegate_auto_grant_id
           from go_native_owner_approvals
          where owner_id=$1 and profile_name=$2 and state='active'",
    )
    .bind(f.scope().owner)
    .bind(MAIN.0)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

fn assert_effective(read: &Value, owner_auto: &str, delegates_explicit: &str, delegate_auto: &str) {
    let effective = &read["value"]["effective"];
    assert_eq!(
        effective["owner_explicit"],
        "not_governed_by_managed_permissions"
    );
    assert_eq!(effective["owner_auto"], owner_auto);
    assert_eq!(effective["delegates_explicit"], delegates_explicit);
    assert_eq!(effective["delegate_auto"], delegate_auto);
    assert_eq!(effective["delegate_auto_requires_both"], true);
    assert_eq!(effective["native_profile_rights"], "separate");
    assert_eq!(effective["paid_readiness"], "not_established");
}

#[tokio::test]
async fn go_permissions_independent_toggles_replay_and_pwa_parity() {
    let pool = testkit::db().await;
    let mut scheduler = acquire_manual_scheduler(&pool).await;
    let (f, _data_tx, _data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    let (conversation, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;

    let catalog_answer = read_ok(&f, execution, generation, json!({})).await;
    assert!(serde_json::to_vec(&catalog_answer).unwrap().len() <= 8192);
    let reference = catalog_answer["references"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "go_permissions")
        .expect("go_permissions catalog reference");
    assert_eq!(reference["actions"], json!(["read", "propose"]));
    assert_eq!(reference["read_rpc"], "settings.read");
    assert_eq!(reference["propose_rpc"], "settings.propose");

    let read = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(read["setting"], "go_permissions");
    assert_eq!(read["actions"], json!(["read", "propose"]));
    assert_eq!(read["value"]["account"], "usage-main");
    assert_eq!(read["value"]["auto_enabled"], false);
    assert_eq!(read["value"]["delegates_allowed"], false);
    assert_eq!(read["value"]["revision"], 0);
    assert_effective(
        &read,
        "disabled",
        "requires_explicit_approval",
        "disabled_auto_and_delegates",
    );
    assert_eq!(read["value"]["affected"]["complete"], true);
    assert_eq!(
        read["value"]["affected"]["unissued_operations"],
        json!({"auto": 0, "delegate": 0, "total": 0})
    );
    assert_eq!(
        read["value"]["affected"]["explicit_approvals"],
        json!({"pending": 0, "granted": 0})
    );
    assert_eq!(read["value_complete"], true);
    assert!(
        read["read_proof"]
            .as_str()
            .is_some_and(|proof| !proof.is_empty())
    );
    assert!(serde_json::to_vec(&read).unwrap().len() <= 8192);
    assert_eq!(permissions_row(&f, "usage-main").await, None);

    let auto_args = proposal(
        "usage-main",
        json!({"auto_enabled": true}),
        &read,
        "synthetic managed auto",
        "go-perm-auto-1",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &auto_args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(pending["status"], "pending_approval");
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(permissions_row(&f, "usage-main").await, None);
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(payload["setting"], "go_permissions");
    assert_eq!(payload["before"]["account"], "usage-main");
    assert_eq!(payload["before"]["auto_enabled"], false);
    assert_eq!(payload["after"]["auto_enabled"], true);
    assert_eq!(payload["after"]["delegates_allowed"], false);
    assert_eq!(payload["after"]["revision"], 1);
    let effect = payload["after"]["effect"].to_string();
    assert!(effect.contains("usage-main"), "{effect}");
    assert!(effect.contains("Авто"), "{effect}");
    assert!(effect.contains("не останавливается"), "{effect}");
    assert!(
        payload["after"]["notice"]
            .as_str()
            .unwrap()
            .contains("Авто")
    );

    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(permissions_row(&f, "usage-main").await, None);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((true, false, 1, 0, 0))
    );
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 1);

    let after_auto = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(after_auto["value"]["auto_enabled"], true);
    assert_eq!(after_auto["value"]["delegates_allowed"], false);
    assert_eq!(after_auto["value"]["revision"], 1);
    assert_effective(
        &after_auto,
        "enabled",
        "requires_explicit_approval",
        "disabled_delegates",
    );
    assert_ne!(after_auto["revision"], read["revision"]);

    let delegates_args = proposal(
        "usage-main",
        json!({"delegates_allowed": true}),
        &after_auto,
        "synthetic managed delegates",
        "go-perm-delegates-1",
    );
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &delegates_args,
    )
    .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let delegates_request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(delegates_request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(payload["after"]["effect"].to_string().contains("делегат"));
    assert_eq!(
        decide(&f, conversation, delegates_request, "allow").await,
        200
    );
    run_settings_change_job(&f, conversation, delegates_request).await;
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((true, true, 2, 0, 0))
    );
    let after_delegates = read_permissions(&f, execution, generation, "usage-main").await;
    assert_effective(&after_delegates, "enabled", "allowed", "enabled");
    assert_eq!(after_delegates["value"]["revision"], 2);

    let replay = call_tool(&f, execution, generation, "settings.propose", &auto_args).await;
    assert_eq!(replay.error_code, "", "{}", replay.error_message);
    let replay: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(replay["request_id"], request.to_string());
    assert_eq!(replay["state"], "decision_applied");
    assert_eq!(replay["replayed"], true);
    let requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests, 2);
    let mut conflict = auto_args.clone();
    conflict["after"] = json!({"auto_enabled": false});
    let refused = call_tool(&f, execution, generation, "settings.propose", &conflict).await;
    assert_eq!(refused.error_code, "invalid_arguments");
    assert!(refused.error_message.contains("operation_key_conflict"));
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 2);

    // Прямой путь владельца использует тот же писатель и событие.
    let pwa = pwa_client(&f);
    let direct = pwa
        .send(
            Method::PUT,
            "/api/v1/go-accounts/usage-pi/permissions",
            Some("pwa-perm-1"),
            Some(json!({
                "auto_enabled": true,
                "delegates_allowed": false,
                "base_revision": 0,
            })),
        )
        .await;
    assert_eq!(direct.status.as_u16(), 200);
    assert_eq!(
        direct.json::<Value>(),
        json!({"auto_enabled": true, "delegates_allowed": false, "revision": 1})
    );
    assert_eq!(
        permissions_row(&f, "usage-pi").await,
        Some((true, false, 1, 0, 0))
    );
    assert_eq!(pair_invalidated_events(&f, "usage-pi").await, 1);
    let pi = read_permissions(&f, execution, generation, "usage-pi").await;
    assert_eq!(pi["value"]["auto_enabled"], true);
    assert_eq!(pi["value"]["delegates_allowed"], false);
    assert_eq!(pi["value"]["revision"], 1);
    assert_effective(
        &pi,
        "enabled",
        "requires_explicit_approval",
        "disabled_delegates",
    );

    // Отзыв работает и без живой связи с машиной: сохранённые права читаются и меняются.
    let direct = pwa
        .send(
            Method::PUT,
            "/api/v1/go-accounts/usage-changed/permissions",
            Some("pwa-perm-offline"),
            Some(json!({
                "auto_enabled": true,
                "delegates_allowed": true,
                "base_revision": 0,
            })),
        )
        .await;
    assert_eq!(direct.status.as_u16(), 200);
    f.hub
        .registry
        .expire_control_for_tests(f.machine.machine_id);
    let offline = read_permissions(&f, execution, generation, "usage-changed").await;
    assert_eq!(offline["value"]["auto_enabled"], true);
    assert_eq!(offline["value"]["delegates_allowed"], true);
    let revoke = proposal(
        "usage-changed",
        json!({"delegates_allowed": false}),
        &offline,
        "synthetic offline delegate revoke",
        "go-perm-offline-revoke",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &revoke).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let offline_request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        decide(&f, conversation, offline_request, "allow").await,
        200
    );
    run_settings_change_job(&f, conversation, offline_request).await;
    assert_eq!(
        permissions_row(&f, "usage-changed").await,
        Some((true, false, 2, 0, 1))
    );
    assert_eq!(pair_invalidated_events(&f, "usage-changed").await, 2);

    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_permissions_withdrawal_effects_hidden_scope_and_consent_failures() {
    let pool = testkit::db().await;
    let mut scheduler = acquire_manual_scheduler(&pool).await;
    let (f, _data_tx, _data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    let owner = f.scope().owner;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    sqlx::query(
        "insert into go_account_permissions
           (owner_id,provider,account,auto_enabled,delegates_allowed,revision,
            auto_epoch,delegate_epoch)
         values($1,'opencode','usage-main',true,true,3,1,1)",
    )
    .bind(owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let pending_approval = add_approval(&f, "usage-main", "pending", conversation).await;
    let granted_approval = add_approval(&f, "usage-main", "granted", conversation).await;
    let consumed_approval = add_approval(&f, "usage-main", "consumed", conversation).await;
    let read = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(read["value"]["auto_enabled"], true);
    assert_eq!(read["value"]["delegates_allowed"], true);
    assert_eq!(read["value"]["revision"], 3);
    assert_eq!(
        read["value"]["affected"]["explicit_approvals"],
        json!({"pending": 1, "granted": 1})
    );
    assert_effective(&read, "enabled", "allowed", "enabled");
    let args = proposal(
        "usage-main",
        json!({"delegates_allowed": false}),
        &read,
        "synthetic managed delegates off",
        "go-perm-withdraw-delegates",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let effect = payload["after"]["effect"].to_string();
    assert!(effect.contains("разов"), "{effect}");
    assert!(effect.contains("2"), "{effect}");
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((true, false, 4, 1, 2))
    );
    for (approval, expected) in [
        (pending_approval, "revoked"),
        (granted_approval, "revoked"),
        (consumed_approval, "consumed"),
    ] {
        let state: String =
            sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
                .bind(approval)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(state, expected);
    }
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 1);

    let read = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(read["value"]["auto_enabled"], true);
    assert_eq!(read["value"]["delegates_allowed"], false);
    assert_eq!(
        read["value"]["affected"]["explicit_approvals"],
        json!({"pending": 0, "granted": 0})
    );
    let args = proposal(
        "usage-main",
        json!({"auto_enabled": false}),
        &read,
        "synthetic managed auto off",
        "go-perm-withdraw-auto",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 5, 2, 2))
    );
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 2);

    // Скрытая область не даёт счётчиков и действующего доказательства.
    let valid_read = read_permissions(&f, execution, generation, "usage-main").await;
    let hidden_conversation =
        testkit::seed_conversation(&f.pool, owner, f.machine.machine_id).await;
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(hidden_conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let hidden_approval = add_approval(&f, "usage-main", "pending", hidden_conversation).await;
    let hidden = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(hidden["value_complete"], false);
    assert!(hidden["read_proof"].is_null());
    assert_eq!(hidden["actions"], json!(["read"]));
    assert!(
        hidden["value"]["incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "hidden_approval")
    );
    assert_eq!(hidden["value"]["affected"]["complete"], false);
    assert!(
        hidden["value"]["affected"]
            .get("explicit_approvals")
            .is_none()
    );
    let stale_args = proposal(
        "usage-main",
        json!({"auto_enabled": true}),
        &valid_read,
        "synthetic hidden scope",
        "go-perm-hidden-scope",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &stale_args).await;
    assert_eq!(response.error_code, "invalid_arguments");
    assert!(
        response.error_message.contains("refresh_selection")
            || response.error_message.contains("incomplete")
    );
    sqlx::query("delete from go_explicit_approvals where approval_id=$1")
        .bind(hidden_approval)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 5, 2, 2))
    );

    // Отказ владельца ничего не меняет.
    let read = read_permissions(&f, execution, generation, "usage-main").await;
    let denied_args = proposal(
        "usage-main",
        json!({"auto_enabled": true}),
        &read,
        "synthetic denied",
        "go-perm-denied",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &denied_args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let denied = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, denied, "deny").await, 200);
    run_settings_change_job(&f, conversation, denied).await;
    assert_eq!(request_state(&f, denied).await, "declined");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 5, 2, 2))
    );
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 2);

    // Возврат прежних байтов через прямой путь меняет ревизию и отзывает карточку.
    let read = read_permissions(&f, execution, generation, "usage-main").await;
    let aba_args = proposal(
        "usage-main",
        json!({"auto_enabled": true}),
        &read,
        "synthetic ABA",
        "go-perm-aba",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &aba_args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let aba = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let pwa = pwa_client(&f);
    for (key, revision, auto) in [("aba-on", 5, true), ("aba-off", 6, false)] {
        let response = pwa
            .send(
                Method::PUT,
                "/api/v1/go-accounts/usage-main/permissions",
                Some(key),
                Some(json!({
                    "auto_enabled": auto,
                    "delegates_allowed": false,
                    "base_revision": revision,
                })),
            )
            .await;
        assert_eq!(response.status.as_u16(), 200);
    }
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 7, 3, 2))
    );
    let events_before_aba = pair_invalidated_events(&f, "usage-main").await;
    assert_eq!(decide(&f, conversation, aba, "allow").await, 200);
    run_settings_change_job(&f, conversation, aba).await;
    assert_eq!(request_state(&f, aba).await, "setting_changed");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 7, 3, 2))
    );
    assert_eq!(
        pair_invalidated_events(&f, "usage-main").await,
        events_before_aba
    );

    // Истёкший срок до применения закрывает карточку без записи.
    let read = read_permissions(&f, execution, generation, "usage-main").await;
    let expired_args = proposal(
        "usage-main",
        json!({"auto_enabled": true}),
        &read,
        "synthetic expired",
        "go-perm-expired",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &expired_args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let expired = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, expired, "allow").await, 200);
    sqlx::query("update requests set expires_at=clock_timestamp()-interval '1 second' where id=$1")
        .bind(expired)
        .execute(&f.pool)
        .await
        .unwrap();
    run_settings_change_job(&f, conversation, expired).await;
    assert_eq!(request_state(&f, expired).await, "expired");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 7, 3, 2))
    );
    assert_eq!(
        pair_invalidated_events(&f, "usage-main").await,
        events_before_aba
    );

    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_permissions_do_not_change_native_pair_grants() {
    let pool = testkit::db().await;
    let mut scheduler = acquire_manual_scheduler(&pool).await;
    let (f, _data_tx, _data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    activate(&f).await;
    reading_now(&f).await;
    let (_, execution, generation) = reader(&f, f.scope().owner, "ask", None).await;
    let pwa = pwa_client(&f);
    let accounts: Value = pwa
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await
        .json();
    let pair = accounts["native_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["profile"] == MAIN.0)
        .expect("native-main pair")
        .clone();
    let live_revision = pair["live_revision"].as_str().expect("live revision");
    let response = pwa
        .send(
            Method::PUT,
            "/api/v1/go-accounts/native-pair",
            Some("native-confirm"),
            Some(json!({"action": "confirm", "revision": live_revision})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 204);
    let before = native_facts(&f).await;
    assert_eq!(before, ("active".into(), None, None, None));

    let read = read_permissions(&f, execution, generation, MAIN.1).await;
    let args = proposal(
        MAIN.1,
        json!({"auto_enabled": true}),
        &read,
        "synthetic managed auto separate from native",
        "go-perm-native-separate",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    let conversation = sqlx::query_scalar("select conversation_id from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(
        permissions_row(&f, MAIN.1).await,
        Some((true, false, 1, 0, 0))
    );
    assert_eq!(native_facts(&f).await, before);
    let accounts: Value = pwa
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await
        .json();
    let pair = accounts["native_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["profile"] == MAIN.0)
        .unwrap()
        .clone();
    assert_eq!(pair["approved"], true);
    assert_eq!(pair["delegates_allowed"], false);
    assert_eq!(pair["owner_auto_allowed"], false);
    assert_eq!(pair["delegate_auto_allowed"], false);

    let response = pwa
        .send(
            Method::PUT,
            "/api/v1/go-accounts/native-pair",
            Some("native-owner-auto"),
            Some(json!({
                "action": "grant_owner_auto",
                "revision": pair["live_revision"],
            })),
        )
        .await;
    assert_eq!(response.status.as_u16(), 204);
    let after_native = native_facts(&f).await;
    assert_eq!(after_native.0, "active");
    assert!(after_native.2.is_some());
    assert!(after_native.1.is_none());
    assert!(after_native.3.is_none());
    assert_eq!(
        permissions_row(&f, MAIN.1).await,
        Some((true, false, 1, 0, 0))
    );

    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_permissions_rejects_bad_scope_roles_and_restore_without_mutation() {
    let pool = testkit::db().await;
    let mut scheduler = acquire_manual_scheduler(&pool).await;
    let (f, _data_tx, _data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    let owner = f.scope().owner;
    let machine = f.scope().machine;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    let business_before: Value = sqlx::query_scalar(
        "select jsonb_build_object(
           'permissions',(select count(*) from go_account_permissions),
           'requests',(select count(*) from requests),
           'operations',(select count(*) from settings_proposal_operations),
           'events',(select count(*) from events where kind='limits_pair_invalidated')
         )",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();

    for forged in [
        json!({"setting": "go_permissions"}),
        json!({"setting": "go_permissions", "go_account": "../bad"}),
        json!({"setting": "go_permissions", "go_account": "0000000000000000000000000000000000000000"}),
        json!({"setting": "go_permissions", "go_account": "usage-main", "go_pair": {
            "machine_id": machine.to_string(), "harness":"opencode",
            "profile": MAIN.0, "usage_source": MAIN.1
        }}),
        json!({"setting": "go_permissions", "go_account": "usage-main", "go_conversion": {
            "kind":"fresh", "account":"usage-main", "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_permissions", "go_account": "usage-main", "go_registration": {
            "kind":"fresh", "account":"usage-main", "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_permissions", "go_account": "usage-main", "go_legacy_conversion": {
            "kind":"conversion", "account":"usage-main", "polling_machine_id": machine.to_string()
        }}),
        json!({"setting": "go_permissions", "go_account": "usage-main", "go_action": "grant"}),
        json!({"setting": "go_permissions", "go_account": "usage-main", "limit": 1}),
        json!({"setting": "go_permissions", "go_account": "usage-main", "cursor": "cursor"}),
    ] {
        let response = call_tool(&f, execution, generation, "settings.read", &forged).await;
        assert_eq!(response.error_code, "invalid_arguments", "{forged}");
        assert!(!response.error_message.contains(&owner.to_string()));
    }
    let unknown = call_tool(
        &f,
        execution,
        generation,
        "settings.read",
        &json!({"setting": "go_permissions", "go_account": "go-not-there"}),
    )
    .await;
    assert_eq!(unknown.error_code, "invalid_arguments");
    assert!(unknown.error_message.contains("not_found"));

    let read = read_permissions(&f, execution, generation, "usage-main").await;
    let hibernate = read_ok(&f, execution, generation, json!({"setting": "hibernate"})).await;
    let base = proposal(
        "usage-main",
        json!({"auto_enabled": true}),
        &read,
        "synthetic invalid proposals",
        "go-perm-invalid",
    );
    let mut after_both = base.clone();
    after_both["after"] = json!({"auto_enabled": true, "delegates_allowed": true});
    let mut after_empty = base.clone();
    after_empty["after"] = json!({});
    let mut after_type = base.clone();
    after_type["after"] = json!({"auto_enabled": "true"});
    let mut after_unknown = base.clone();
    after_unknown["after"] = json!({"unknown": true});
    let mut after_extra = base.clone();
    after_extra["after"] = json!({"auto_enabled": true, "extra": 1});
    let mut no_account = base.clone();
    no_account.as_object_mut().unwrap().remove("go_account");
    let mut cross_proof = base.clone();
    cross_proof["read_proof"] = hibernate["read_proof"].clone();
    let mut no_proof = base.clone();
    no_proof.as_object_mut().unwrap().remove("read_proof");
    let noop = proposal(
        "usage-main",
        json!({"auto_enabled": false}),
        &read,
        "synthetic noop",
        "go-perm-noop",
    );
    let mut stale_revision = base.clone();
    stale_revision["base_revision"] = json!(read["revision"].as_i64().unwrap() + 1);
    let mut mixed_pair = base.clone();
    mixed_pair["go_pair"] = json!({
        "machine_id": machine.to_string(), "harness":"opencode",
        "profile": MAIN.0, "usage_source": MAIN.1
    });
    let mut mixed_registration = base.clone();
    mixed_registration["go_registration"] = json!({
        "kind":"fresh", "account":"usage-main", "polling_machine_id": machine.to_string()
    });
    let mut mixed_legacy = base.clone();
    mixed_legacy["go_legacy_conversion"] = json!({
        "kind":"conversion", "account":"usage-main", "polling_machine_id": machine.to_string()
    });
    let mut mixed_snippet = base.clone();
    mixed_snippet["snippet_id"] = json!(Uuid::now_v7().to_string());
    let mut mixed_schedule = base.clone();
    mixed_schedule["schedule_id"] = json!(Uuid::now_v7().to_string());
    let unknown_account = proposal(
        "go-not-there",
        json!({"auto_enabled": true}),
        &read,
        "synthetic unknown account",
        "go-perm-unknown-account",
    );
    for (label, args) in [
        ("both", after_both),
        ("empty", after_empty),
        ("type", after_type),
        ("unknown", after_unknown),
        ("extra", after_extra),
        ("no_account", no_account),
        ("cross_proof", cross_proof),
        ("no_proof", no_proof),
        ("noop", noop),
        ("stale_revision", stale_revision),
        ("mixed_pair", mixed_pair),
        ("mixed_registration", mixed_registration),
        ("mixed_legacy", mixed_legacy),
        ("mixed_snippet", mixed_snippet),
        ("mixed_schedule", mixed_schedule),
        ("unknown_account", unknown_account),
    ] {
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "invalid_arguments", "{label}: {args}");
        assert!(!response.error_message.contains(&owner.to_string()));
    }

    for (label, mode, parent) in [
        ("delegate", "ask", Some(conversation)),
        ("read_only", "read_only", None),
    ] {
        let (other_conversation, other_execution, other_generation) =
            reader(&f, owner, mode, parent).await;
        let response = call_tool(
            &f,
            other_execution,
            other_generation,
            "settings.read",
            &json!({"setting": "go_permissions", "go_account": "usage-main"}),
        )
        .await;
        assert_eq!(response.error_code, "read_only_session", "{label}");
        assert!(!response.result_json.contains("usage-main"));
        let response = call_tool(
            &f,
            other_execution,
            other_generation,
            "settings.propose",
            &base,
        )
        .await;
        assert_eq!(response.error_code, "read_only_session", "{label}");
        assert!(!response.error_message.contains("usage-main"));
        let _ = other_conversation;
    }

    let business_after: Value = sqlx::query_scalar(
        "select jsonb_build_object(
           'permissions',(select count(*) from go_account_permissions),
           'requests',(select count(*) from requests),
           'operations',(select count(*) from settings_proposal_operations),
           'events',(select count(*) from events where kind='limits_pair_invalidated')
         )",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(business_after, business_before);

    let fresh = read_permissions(&f, execution, generation, "usage-main").await;
    let restore_args = proposal(
        "usage-main",
        json!({"auto_enabled": true}),
        &fresh,
        "synthetic restore change",
        "go-perm-restore",
    );
    sqlx::query("update installation set restore_generation=$1")
        .bind(Uuid::now_v7())
        .execute(&f.pool)
        .await
        .unwrap();
    let response = call_tool(&f, execution, generation, "settings.propose", &restore_args).await;
    assert_eq!(response.error_code, "capability_missing");
    assert!(!response.error_message.contains("usage-main"));
    assert_eq!(permissions_row(&f, "usage-main").await, None);

    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

const SYNTHETIC_BINDING_PROFILE: u128 = 701;
const SYNTHETIC_BINDING_REVISION: u128 = 702;

async fn permissions_fixture(pool: PgPool) -> (Fixture, Singleton) {
    let scheduler = acquire_manual_scheduler(&pool).await;
    let (f, _data_tx, _data_down) =
        Fixture::with_start_data_scheduler_session_tools(pool, catalog(), long_scheduler()).await;
    (f, scheduler)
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

async fn set_permissions_row(
    f: &Fixture,
    account: &str,
    auto_enabled: bool,
    delegates_allowed: bool,
    revision: i64,
    auto_epoch: i64,
    delegate_epoch: i64,
) {
    sqlx::query(
        "insert into go_account_permissions
           (owner_id,provider,account,auto_enabled,delegates_allowed,revision,
            auto_epoch,delegate_epoch)
         values($1,'opencode',$2,$3,$4,$5,$6,$7)
         on conflict (owner_id,provider,account) do update set
           auto_enabled=excluded.auto_enabled,
           delegates_allowed=excluded.delegates_allowed,
           revision=excluded.revision,
           auto_epoch=excluded.auto_epoch,
           delegate_epoch=excluded.delegate_epoch,
           updated_at=clock_timestamp()",
    )
    .bind(f.scope().owner)
    .bind(account)
    .bind(auto_enabled)
    .bind(delegates_allowed)
    .bind(revision)
    .bind(auto_epoch)
    .bind(delegate_epoch)
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn seed_named_chat(f: &Fixture, owner: Uuid, account: &str) -> Uuid {
    let conversation = testkit::seed_conversation(&f.pool, owner, f.machine.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='opencode', workdir='/tmp/project', memory_domain='work', model=$2
          where id=$1",
    )
    .bind(conversation)
    .bind(MODEL)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_chat_bindings
           (conversation_id,owner_id,machine_id,harness,account,profile_id,
            current_binding_revision,last_account_revision,last_catalog_generation)
         values($1,$2,$3,'opencode',$4,$5,$6,1,1)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(f.machine.machine_id)
    .bind(account)
    .bind(Uuid::from_u128(SYNTHETIC_BINDING_PROFILE))
    .bind(Uuid::from_u128(SYNTHETIC_BINDING_REVISION))
    .execute(&f.pool)
    .await
    .unwrap();
    conversation
}

async fn seed_unissued_command(
    f: &Fixture,
    conversation: Uuid,
    account: &str,
    kind: &str,
    actor: &str,
    intent: &str,
) -> (Uuid, Option<Uuid>) {
    let owner = f.scope().owner;
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,
                              dispatch_attempt)
         values($1,$2,$3,$4,'{}'::jsonb,'pending',0)",
    )
    .bind(command)
    .bind(f.machine.machine_id)
    .bind(conversation)
    .bind(kind)
    .execute(&f.pool)
    .await
    .unwrap();
    let input = if kind == "go_input" {
        let input = Uuid::now_v7();
        sqlx::query(
            "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,
                                content,state,command_id,received_at)
             values($1,$2,$3,
                    (select coalesce(max(input_seq),0)+1 from inputs where conversation_id=$2),
                    $4,'[]'::jsonb,'queued',$5,clock_timestamp())",
        )
        .bind(input)
        .bind(conversation)
        .bind(owner)
        .bind(format!("synthetic-input-{input}"))
        .bind(command)
        .execute(&f.pool)
        .await
        .unwrap();
        Some(input)
    } else {
        None
    };
    sqlx::query(
        "insert into go_command_policies
           (command_id,owner_id,conversation_id,actor,origin,intent,approval_id)
         values($1,$2,$3,$4,'new_chat',$5,null)",
    )
    .bind(command)
    .bind(owner)
    .bind(conversation)
    .bind(actor)
    .bind(intent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_command_bindings
           (command_id,conversation_id,machine_id,harness,account,profile_id,
            binding_revision,account_revision,catalog_generation,model,pricing,kind)
         values($1,$2,$3,'opencode',$4,$5,$6,1,1,$7,'paid',$8)",
    )
    .bind(command)
    .bind(conversation)
    .bind(f.machine.machine_id)
    .bind(account)
    .bind(Uuid::from_u128(SYNTHETIC_BINDING_PROFILE))
    .bind(Uuid::from_u128(SYNTHETIC_BINDING_REVISION))
    .bind(MODEL)
    .bind(kind)
    .execute(&f.pool)
    .await
    .unwrap();
    (command, input)
}

async fn seed_schedule(f: &Fixture, owner: Uuid, conversation: Uuid, account: &str) -> Uuid {
    let schedule = Uuid::now_v7();
    sqlx::query(
        "insert into schedules
           (id,owner_id,name,enabled,cron,timezone,target,prompt,next_fire_at,
            memory_domain,go_intent,go_account)
         values($1,$2,'synthetic-permissions-schedule',true,'0 11 * * *','UTC',
                jsonb_build_object('kind','existing_session','conversation_id',$3::text),
                'synthetic prompt',clock_timestamp()+interval '1 day','work','explicit',$4)",
    )
    .bind(schedule)
    .bind(owner)
    .bind(conversation)
    .bind(account)
    .execute(&f.pool)
    .await
    .unwrap();
    schedule
}

async fn seed_rule(f: &Fixture, owner: Uuid, account: &str, provider_group: &str) {
    sqlx::query(
        "insert into quota_binding_overrides
           (owner_id,machine_id,harness,group_kind,provider_group,target_kind,
            target_subscription,target_account,revision)
         values($1,$2,'opencode','prefix',$3,'pair','opencode',$4,1)",
    )
    .bind(owner)
    .bind(f.machine.machine_id)
    .bind(provider_group)
    .bind(account)
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn approval_state(f: &Fixture, approval: Uuid) -> Option<String> {
    sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
        .bind(approval)
        .fetch_optional(&f.pool)
        .await
        .unwrap()
}

async fn command_state(f: &Fixture, command: Uuid) -> Option<(String, String)> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("select delivery_state,last_status from commands where id=$1")
            .bind(command)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    row.map(|(state, last)| (state, last.unwrap_or_default()))
}

async fn input_state(f: &Fixture, input: Uuid) -> Option<String> {
    sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input)
        .fetch_optional(&f.pool)
        .await
        .unwrap()
}

async fn conversation_event_count(f: &Fixture, conversation: Uuid, kind: &str) -> i64 {
    sqlx::query_scalar("select count(*) from events where conversation_id=$1 and kind=$2")
        .bind(conversation)
        .bind(kind)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn go_permissions_stale_same_count_replacements_and_aba_across_stages() {
    // Подмена одобрения с тем же числом до согласия: старое доказательство не разрешает B.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        set_permissions_row(&f, "usage-main", true, true, 3, 1, 1).await;
        let approval_a = add_approval(&f, "usage-main", "pending", conversation).await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        assert_eq!(read["value_complete"], true, "{read}");
        let args = proposal(
            "usage-main",
            json!({"delegates_allowed": false}),
            &read,
            "synthetic approval replacement consent",
            "go-perm-replace-allow",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        sqlx::query("delete from go_explicit_approvals where approval_id=$1")
            .bind(approval_a)
            .execute(&f.pool)
            .await
            .unwrap();
        let approval_b = add_approval(&f, "usage-main", "pending", conversation).await;
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        let rejection: Option<String> = sqlx::query_scalar(
            "select reason from settings_consent_rejections where request_id=$1",
        )
        .bind(request)
        .fetch_optional(&f.pool)
        .await
        .unwrap();
        assert_eq!(rejection.as_deref(), Some("setting_changed"));
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(
            permissions_row(&f, "usage-main").await,
            Some((true, true, 3, 1, 1))
        );
        assert_eq!(
            approval_state(&f, approval_b).await.as_deref(),
            Some("pending")
        );
        assert_eq!(approval_state(&f, approval_a).await, None);
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Подмена и возврат состояния ожидающего одобрения при отложенном применении.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        set_permissions_row(&f, "usage-main", true, true, 3, 1, 1).await;
        let approval_a = add_approval(&f, "usage-main", "pending", conversation).await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        let args = proposal(
            "usage-main",
            json!({"delegates_allowed": false}),
            &read,
            "synthetic delayed approval replacement",
            "go-perm-replace-delayed",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        assert_eq!(request_state(&f, request).await, "decision_saved");
        sqlx::query("delete from go_explicit_approvals where approval_id=$1")
            .bind(approval_a)
            .execute(&f.pool)
            .await
            .unwrap();
        let approval_b = add_approval(&f, "usage-main", "pending", conversation).await;
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(
            permissions_row(&f, "usage-main").await,
            Some((true, true, 3, 1, 1))
        );
        assert_eq!(
            approval_state(&f, approval_b).await.as_deref(),
            Some("pending")
        );
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;

        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        set_permissions_row(&f, "usage-main", true, true, 3, 1, 1).await;
        let approval = add_approval(&f, "usage-main", "pending", conversation).await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        let args = proposal(
            "usage-main",
            json!({"delegates_allowed": false}),
            &read,
            "synthetic approval ABA",
            "go-perm-approval-aba",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        sqlx::query(
            "update go_explicit_approvals
                set state='granted',decided_at=clock_timestamp(),updated_at=clock_timestamp()
              where approval_id=$1",
        )
        .bind(approval)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "update go_explicit_approvals
                set state='pending',decided_at=null,updated_at=clock_timestamp()
              where approval_id=$1",
        )
        .bind(approval)
        .execute(&f.pool)
        .await
        .unwrap();
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(
            approval_state(&f, approval).await.as_deref(),
            Some("pending")
        );
        assert_eq!(
            permissions_row(&f, "usage-main").await,
            Some((true, true, 3, 1, 1))
        );
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Подмена привязки чата с тем же числом.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        set_permissions_row(&f, "usage-main", true, true, 3, 1, 1).await;
        let chat_a = seed_named_chat(&f, owner, "usage-main").await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        assert_eq!(
            read["value"]["affected"]["conversations"]["bound"], 1,
            "{read}"
        );
        let args = proposal(
            "usage-main",
            json!({"delegates_allowed": false}),
            &read,
            "synthetic binding replacement",
            "go-perm-binding-replace",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        sqlx::query("delete from go_chat_bindings where conversation_id=$1")
            .bind(chat_a)
            .execute(&f.pool)
            .await
            .unwrap();
        let chat_b = seed_named_chat(&f, owner, "usage-main").await;
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(
            permissions_row(&f, "usage-main").await,
            Some((true, true, 3, 1, 1))
        );
        let bound: i64 =
            sqlx::query_scalar("select count(*) from go_chat_bindings where conversation_id=$1")
                .bind(chat_b)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(bound, 1);
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Подмена правила с тем же числом.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        set_permissions_row(&f, "usage-main", true, true, 3, 1, 1).await;
        seed_rule(&f, owner, "usage-main", "synthetic-rule-a").await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        assert_eq!(read["value"]["affected"]["rules"]["total"], 1, "{read}");
        let args = proposal(
            "usage-main",
            json!({"delegates_allowed": false}),
            &read,
            "synthetic rule replacement",
            "go-perm-rule-replace",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        sqlx::query(
            "delete from quota_binding_overrides
              where owner_id=$1 and machine_id=$2 and harness='opencode'
                and group_kind='prefix' and provider_group='synthetic-rule-a'",
        )
        .bind(owner)
        .bind(f.machine.machine_id)
        .execute(&f.pool)
        .await
        .unwrap();
        seed_rule(&f, owner, "usage-main", "synthetic-rule-b").await;
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(
            permissions_row(&f, "usage-main").await,
            Some((true, true, 3, 1, 1))
        );
        let rules: i64 = sqlx::query_scalar(
            "select count(*) from quota_binding_overrides
              where owner_id=$1 and target_account='usage-main'",
        )
        .bind(owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(rules, 1);
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Возврат расписания к прежним байтам не отзывает монотонные поколения.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        set_permissions_row(&f, "usage-main", true, true, 3, 1, 1).await;
        let schedule = seed_schedule(&f, owner, conversation, "usage-main").await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        assert_eq!(read["value"]["affected"]["schedules"]["total"], 1, "{read}");
        let args = proposal(
            "usage-main",
            json!({"delegates_allowed": false}),
            &read,
            "synthetic schedule ABA",
            "go-perm-schedule-aba",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        sqlx::query("update schedules set name='changed-synthetic-schedule' where id=$1")
            .bind(schedule)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("update schedules set name='synthetic-permissions-schedule' where id=$1")
            .bind(schedule)
            .execute(&f.pool)
            .await
            .unwrap();
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(
            permissions_row(&f, "usage-main").await,
            Some((true, true, 3, 1, 1))
        );
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Подмена неисполненной команды с тем же числом.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        set_permissions_row(&f, "usage-main", true, false, 1, 0, 0).await;
        let chat = seed_named_chat(&f, owner, "usage-main").await;
        let (command_a, _) =
            seed_unissued_command(&f, chat, "usage-main", "go_start", "owner", "auto").await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        assert_eq!(
            read["value"]["affected"]["unissued_operations"]["total"], 1,
            "{read}"
        );
        let args = proposal(
            "usage-main",
            json!({"auto_enabled": false}),
            &read,
            "synthetic command replacement",
            "go-perm-command-replace",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        sqlx::query("delete from commands where id=$1")
            .bind(command_a)
            .execute(&f.pool)
            .await
            .unwrap();
        let (command_b, _) =
            seed_unissued_command(&f, chat, "usage-main", "go_start", "owner", "auto").await;
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(
            permissions_row(&f, "usage-main").await,
            Some((true, false, 1, 0, 0))
        );
        assert_eq!(
            command_state(&f, command_b).await.map(|(state, _)| state),
            Some("pending".to_owned())
        );
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Возврат жизненного цикла к прежним байтам при отложенном применении.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        activate(&f).await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        let args = proposal(
            "usage-main",
            json!({"auto_enabled": true}),
            &read,
            "synthetic lifecycle ABA",
            "go-perm-lifecycle-aba",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "", "{}", response.error_message);
        let pending: Value = serde_json::from_str(&response.result_json).unwrap();
        let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(decide(&f, conversation, request, "allow").await, 200);
        sqlx::query(
            "update quota_pair_lifecycle set origin='converted'
              where owner_id=$1 and provider='opencode' and account='usage-main'",
        )
        .bind(owner)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "update quota_pair_lifecycle set origin='fresh'
              where owner_id=$1 and provider='opencode' and account='usage-main'",
        )
        .bind(owner)
        .execute(&f.pool)
        .await
        .unwrap();
        run_settings_change_job(&f, conversation, request).await;
        assert_eq!(request_state(&f, request).await, "setting_changed");
        assert_eq!(permissions_row(&f, "usage-main").await, None);
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }
}

#[tokio::test]
async fn go_permissions_oversized_scope_and_trusted_context_fail_closed() {
    // Слишком большая область: ограниченное неполное чтение без доказательства и предложения.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        sqlx::query(
            "insert into go_explicit_approvals
               (approval_id,owner_id,operation_key,requested_by_conversation_id,
                machine_id,harness,account,profile_id,binding_revision,account_revision,
                catalog_generation,model,pricing,state,requested_at,updated_at)
             select gen_random_uuid(),$1,'oversized-'||g,$2,$3,'opencode','usage-main',
                    $4,$5,1,1,$6,'paid','pending',clock_timestamp(),clock_timestamp()
               from generate_series(1,70) g",
        )
        .bind(owner)
        .bind(conversation)
        .bind(f.machine.machine_id)
        .bind(Uuid::from_u128(101))
        .bind(Uuid::from_u128(102))
        .bind(MODEL)
        .execute(&f.pool)
        .await
        .unwrap();
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        assert_eq!(read["value_complete"], false);
        assert_eq!(read["actions"], json!(["read"]));
        assert!(read["read_proof"].is_null());
        assert_eq!(read["value"]["affected"]["complete"], false);
        assert!(
            read["value"]["incomplete"]
                .as_array()
                .unwrap()
                .iter()
                .any(|code| code == "response_budget"),
            "{read}"
        );
        assert!(!read.to_string().contains("oversized-"));
        assert!(serde_json::to_vec(&read).unwrap().len() <= 32 * 1024);
        let proofs: i64 = sqlx::query_scalar("select count(*) from settings_read_proofs")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(proofs, 0);
        let args = proposal(
            "usage-main",
            json!({"auto_enabled": true}),
            &read,
            "synthetic oversized scope",
            "go-perm-oversized",
        );
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "invalid_arguments");
        assert!(response.error_message.contains("incomplete"));
        let requests: i64 = sqlx::query_scalar("select count(*) from requests")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(requests, 0);
        assert_eq!(permissions_row(&f, "usage-main").await, None);
        assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Нет доверенного контекста вызывающего: чтение и предложение отказывают без побочных действий.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        let args = proposal(
            "usage-main",
            json!({"auto_enabled": true}),
            &read,
            "synthetic missing trusted context",
            "go-perm-missing-context",
        );
        let context = generic_context(&f);
        let caller = generic_caller(&f, conversation, execution);
        let error = session_tools::call(
            &context,
            &caller,
            "settings.read",
            json!({"setting": "go_permissions", "go_account": "usage-main"}),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ToolErrorCode::CapabilityMissing);
        assert!(!error.message.contains("usage-main"));
        let error = session_tools::call(&context, &caller, "settings.propose", args)
            .await
            .unwrap_err();
        assert_eq!(error.code, ToolErrorCode::CapabilityMissing);
        let requests: i64 = sqlx::query_scalar("select count(*) from requests")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(requests, 0);
        assert_eq!(permissions_row(&f, "usage-main").await, None);
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }

    // Поколение восстановления контекста не совпадает с установкой.
    {
        let pool = testkit::db().await;
        let (f, mut scheduler) = permissions_fixture(pool).await;
        let owner = f.scope().owner;
        let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
        let read = read_permissions(&f, execution, generation, "usage-main").await;
        let args = proposal(
            "usage-main",
            json!({"auto_enabled": true}),
            &read,
            "synthetic mismatched restore",
            "go-perm-mismatched-context",
        );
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
            &json!({"setting": "go_permissions", "go_account": "usage-main"}),
        )
        .await;
        assert_eq!(response.error_code, "capability_missing");
        assert!(!response.error_message.contains("usage-main"));
        let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
        assert_eq!(response.error_code, "capability_missing");
        assert!(!response.error_message.contains("usage-main"));
        let requests: i64 = sqlx::query_scalar("select count(*) from requests")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(requests, 0);
        assert_eq!(permissions_row(&f, "usage-main").await, None);
        let _ = conversation;
        assert!(scheduler.still_held().await);
        scheduler.release().await;
    }
}

#[tokio::test]
async fn go_permissions_successful_withdrawal_affects_unissued_operation() {
    let pool = testkit::db().await;
    let (f, mut scheduler) = permissions_fixture(pool).await;
    let owner = f.scope().owner;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    set_permissions_row(&f, "usage-main", true, false, 1, 0, 0).await;
    let chat = seed_named_chat(&f, owner, "usage-main").await;
    let (command, input) =
        seed_unissued_command(&f, chat, "usage-main", "go_input", "owner", "auto").await;
    let input = input.expect("go_input has an input row");
    let read = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(read["value_complete"], true, "{read}");
    assert_eq!(
        read["value"]["affected"]["unissued_operations"],
        json!({"auto": 1, "delegate": 0, "total": 1})
    );
    assert_eq!(
        read["value"]["affected"]["conversations"]["with_unissued_operations"],
        1
    );
    let args = proposal(
        "usage-main",
        json!({"auto_enabled": false}),
        &read,
        "synthetic successful withdrawal",
        "go-perm-withdraw-command",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 2, 1, 0))
    );
    assert_eq!(
        command_state(&f, command).await,
        Some((
            "completed".to_owned(),
            "rejected_before_transmission".to_owned()
        ))
    );
    assert_eq!(input_state(&f, input).await.as_deref(), Some("rejected"));
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 1);
    assert!(conversation_event_count(&f, chat, "input_state_changed").await >= 1);
    let after = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(
        after["value"]["affected"]["unissued_operations"],
        json!({"auto": 0, "delegate": 0, "total": 0})
    );
    assert_eq!(after["value"]["auto_enabled"], false);
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_permissions_deadline_during_write_rolls_back_everything() {
    let pool = testkit::db().await;
    let (f, mut scheduler) = permissions_fixture(pool).await;
    let owner = f.scope().owner;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    set_permissions_row(&f, "usage-main", true, true, 1, 0, 0).await;
    let approval = add_approval(&f, "usage-main", "pending", conversation).await;
    let chat = seed_named_chat(&f, owner, "usage-main").await;
    let (command, input) =
        seed_unissued_command(&f, chat, "usage-main", "go_input", "delegate", "explicit").await;
    let input = input.expect("go_input has an input row");
    let read = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(read["value_complete"], true, "{read}");
    assert_eq!(
        read["value"]["affected"]["explicit_approvals"],
        json!({"pending": 1, "granted": 0})
    );
    assert_eq!(
        read["value"]["affected"]["unissued_operations"],
        json!({"auto": 0, "delegate": 1, "total": 1})
    );
    let args = proposal(
        "usage-main",
        json!({"delegates_allowed": false}),
        &read,
        "synthetic deadline withdrawal",
        "go-perm-deadline-write",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();
    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    assert_eq!(request_state(&f, request).await, "decision_saved");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((true, true, 1, 0, 0))
    );
    assert_eq!(
        approval_state(&f, approval).await.as_deref(),
        Some("pending")
    );
    assert_eq!(
        command_state(&f, command).await.map(|(state, _)| state),
        Some("pending".to_owned())
    );
    assert_eq!(input_state(&f, input).await.as_deref(), Some("queued"));

    sqlx::query("create sequence go_permissions_deadline_hits")
        .execute(&f.pool)
        .await
        .unwrap();
    let before_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_permissions_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(before_sequence, (1, false));
    let probe = format!(
        "create or replace function go_permissions_deadline_probe() returns trigger
          language plpgsql as $probe$
         begin
           perform nextval('go_permissions_deadline_hits');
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
        "create trigger go_permissions_deadline_trigger
           before update on go_account_permissions
           for each row
           when (OLD.owner_id = '{}'::uuid and OLD.account = 'usage-main'
                 and NEW.revision > OLD.revision)
           execute function go_permissions_deadline_probe()",
        owner
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger))
        .execute(&f.pool)
        .await
        .unwrap();

    run_settings_change_job(&f, conversation, request).await;
    let after_sequence: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_permissions_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(after_sequence, (1, true));
    assert_eq!(request_state(&f, request).await, "expired");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((true, true, 1, 0, 0))
    );
    assert_eq!(
        approval_state(&f, approval).await.as_deref(),
        Some("pending")
    );
    assert_eq!(
        command_state(&f, command).await.map(|(state, _)| state),
        Some("pending".to_owned())
    );
    assert_eq!(input_state(&f, input).await.as_deref(), Some("queued"));
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);
    assert_eq!(
        conversation_event_count(&f, chat, "input_state_changed").await,
        0
    );

    let replay = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(replay.error_code, "", "{}", replay.error_message);
    let replay: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(replay["state"], "expired");
    assert_eq!(replay["replayed"], true);
    let sequence_after_replay: (i64, bool) =
        sqlx::query_as("select last_value, is_called from go_permissions_deadline_hits")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(sequence_after_replay, after_sequence);
    let requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(requests, 1);
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((true, true, 1, 0, 0))
    );
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

fn command_dependency_key(command: Uuid) -> String {
    format!("value:go_permissions_command:{command}")
}

async fn dependency_generation(f: &Fixture, key: &str) -> i64 {
    sqlx::query_scalar(
        "select coalesce((select generation from settings_dependency_generations
                           where scope_key=$1),0)",
    )
    .bind(key)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

async fn insert_non_go_command(f: &Fixture, conversation: Uuid) -> Uuid {
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,
                              dispatch_attempt)
         values($1,$2,$3,'interrupt','{}'::jsonb,'pending',0)",
    )
    .bind(command)
    .bind(f.machine.machine_id)
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    command
}

#[tokio::test]
async fn go_permissions_command_tracking_ignores_unrelated_commands_and_keeps_candidate_monotonic()
{
    let pool = testkit::db().await;
    let (f, mut scheduler) = permissions_fixture(pool).await;
    let owner = f.scope().owner;
    let (conversation, execution, generation) = reader(&f, owner, "ask", None).await;
    set_permissions_row(&f, "usage-main", true, false, 1, 0, 0).await;
    let chat = seed_named_chat(&f, owner, "usage-main").await;
    let (candidate, input) =
        seed_unissued_command(&f, chat, "usage-main", "go_input", "owner", "auto").await;
    let input = input.expect("go_input has an input row");
    let common_key = format!("value:go_permissions_scope:{owner}:usage-main");
    let common_before = dependency_generation(&f, &common_key).await;

    // Обычная чужая команда не создаёт строку зависимости и не двигает область.
    let unrelated = insert_non_go_command(&f, conversation).await;
    assert_eq!(
        dependency_generation(&f, &command_dependency_key(unrelated)).await,
        0
    );
    assert_eq!(dependency_generation(&f, &common_key).await, common_before);
    sqlx::query("update commands set delivery_state='completed' where id=$1")
        .bind(unrelated)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        dependency_generation(&f, &command_dependency_key(unrelated)).await,
        0
    );
    assert_eq!(dependency_generation(&f, &common_key).await, common_before);
    sqlx::query("delete from commands where id=$1")
        .bind(unrelated)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        dependency_generation(&f, &command_dependency_key(unrelated)).await,
        0
    );
    assert_eq!(dependency_generation(&f, &common_key).await, common_before);

    // Положительный контроль: подходящая go_input-команда двигает поколение
    // при захвате и смене доставки, а возврат прежних значений не откатывает его.
    let candidate_key = command_dependency_key(candidate);
    let g0 = dependency_generation(&f, &candidate_key).await;
    assert!(g0 > 0, "tracked go_input must have a command dependency");
    sqlx::query("update commands set dispatch_claimed_at=clock_timestamp() where id=$1")
        .bind(candidate)
        .execute(&f.pool)
        .await
        .unwrap();
    let g1 = dependency_generation(&f, &candidate_key).await;
    assert!(g1 > g0);
    sqlx::query("update commands set dispatch_claimed_at=null where id=$1")
        .bind(candidate)
        .execute(&f.pool)
        .await
        .unwrap();
    let g2 = dependency_generation(&f, &candidate_key).await;
    assert!(g2 > g1);
    sqlx::query("update commands set delivery_state='stored_on_machine' where id=$1")
        .bind(candidate)
        .execute(&f.pool)
        .await
        .unwrap();
    let g3 = dependency_generation(&f, &candidate_key).await;
    assert!(g3 > g2);
    sqlx::query("update commands set delivery_state='pending' where id=$1")
        .bind(candidate)
        .execute(&f.pool)
        .await
        .unwrap();
    let g4 = dependency_generation(&f, &candidate_key).await;
    assert!(g4 > g3);
    let common_before_traffic = dependency_generation(&f, &common_key).await;

    let read = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(read["value_complete"], true, "{read}");
    assert_eq!(
        read["value"]["affected"]["unissued_operations"]["total"], 1,
        "{read}"
    );
    let args = proposal(
        "usage-main",
        json!({"auto_enabled": false}),
        &read,
        "synthetic unrelated command traffic",
        "go-perm-unrelated-traffic",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();

    let unrelated_again = insert_non_go_command(&f, conversation).await;
    sqlx::query("update commands set delivery_state='completed' where id=$1")
        .bind(unrelated_again)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("delete from commands where id=$1")
        .bind(unrelated_again)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        dependency_generation(&f, &command_dependency_key(unrelated_again)).await,
        0
    );
    assert_eq!(
        dependency_generation(&f, &common_key).await,
        common_before_traffic
    );

    assert_eq!(decide(&f, conversation, request, "allow").await, 200);
    run_settings_change_job(&f, conversation, request).await;
    assert_eq!(request_state(&f, request).await, "decision_applied");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((false, false, 2, 1, 0))
    );
    assert_eq!(
        command_state(&f, candidate).await,
        Some((
            "completed".to_owned(),
            "rejected_before_transmission".to_owned()
        ))
    );
    assert_eq!(input_state(&f, input).await.as_deref(), Some("rejected"));
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}

#[tokio::test]
async fn go_permissions_evidence_does_not_retain_purged_chat_and_stale_consent() {
    let pool = testkit::db().await;
    let (f, mut scheduler) = permissions_fixture(pool).await;
    let owner = f.scope().owner;
    let (caller, execution, generation) = reader(&f, owner, "ask", None).await;
    set_permissions_row(&f, "usage-main", true, true, 1, 0, 0).await;
    let affected = seed_named_chat(&f, owner, "usage-main").await;
    let (command, input) =
        seed_unissued_command(&f, affected, "usage-main", "go_input", "owner", "auto").await;
    assert!(input.is_some());
    let approval = add_approval(&f, "usage-main", "pending", affected).await;

    let main_read = read_permissions(&f, execution, generation, "usage-main").await;
    assert_eq!(main_read["value_complete"], true, "{main_read}");
    assert_eq!(
        main_read["value"]["affected"]["unissued_operations"]["total"], 1,
        "{main_read}"
    );
    assert_eq!(
        main_read["value"]["affected"]["conversations"]["bound"], 1,
        "{main_read}"
    );
    assert_eq!(
        main_read["value"]["affected"]["explicit_approvals"],
        json!({"pending": 1, "granted": 0})
    );
    let pi_read = read_permissions(&f, execution, generation, "usage-pi").await;
    assert_eq!(pi_read["value_complete"], true, "{pi_read}");

    let args = proposal(
        "usage-main",
        json!({"delegates_allowed": false}),
        &main_read,
        "synthetic purged affected chat consent",
        "go-perm-purged-chat-consent",
    );
    let response = call_tool(&f, execution, generation, "settings.propose", &args).await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let pending: Value = serde_json::from_str(&response.result_json).unwrap();
    let request = Uuid::parse_str(pending["request_id"].as_str().unwrap()).unwrap();

    canterlot_hub::deletion::trash(
        &f.pool,
        owner,
        affected,
        "go-perm-trash-affected",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let directory = testkit::scratch_dir().unwrap();
    let (_config, blobs) = testkit::test_blob_store(directory.path());
    canterlot_hub::deletion::purge(
        &f.pool,
        blobs.as_ref(),
        owner,
        affected,
        chrono::DateTime::<Utc>::MAX_UTC,
        "go-perm-purge-affected",
        Uuid::now_v7(),
    )
    .await
    .unwrap();

    for needle in [
        affected.to_string(),
        command.to_string(),
        approval.to_string(),
    ] {
        let dependencies: i64 = sqlx::query_scalar(
            "select count(*) from settings_dependency_generations
              where strpos(scope_key,$1)>0",
        )
        .bind(&needle)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(dependencies, 0, "dependency leak for {needle}");
        let proofs: i64 = sqlx::query_scalar(
            "select count(*) from settings_read_proofs t
              where strpos(t::text,$1)>0",
        )
        .bind(&needle)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(proofs, 0, "proof leak for {needle}");
        let proposals: i64 = sqlx::query_scalar(
            "select count(*) from settings_proposal_bases t
              where strpos(t::text,$1)>0",
        )
        .bind(&needle)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(proposals, 0, "proposal leak for {needle}");
    }

    assert_eq!(decide(&f, caller, request, "allow").await, 200);
    run_settings_change_job(&f, caller, request).await;
    assert_eq!(request_state(&f, request).await, "setting_changed");
    assert_eq!(
        permissions_row(&f, "usage-main").await,
        Some((true, true, 1, 0, 0))
    );
    assert_eq!(pair_invalidated_events(&f, "usage-main").await, 0);

    let unrelated_args = proposal(
        "usage-pi",
        json!({"auto_enabled": true}),
        &pi_read,
        "synthetic unrelated proof after purge",
        "go-perm-unrelated-proof",
    );
    let response = call_tool(
        &f,
        execution,
        generation,
        "settings.propose",
        &unrelated_args,
    )
    .await;
    assert_eq!(response.error_code, "", "{}", response.error_message);
    let unrelated: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(unrelated["status"], "pending_approval");
    assert!(scheduler.still_held().await);
    scheduler.release().await;
}
