use std::sync::Arc;
use std::time::Duration;

use canterlot_hub::{
    config::{LimitsConfig, SessionToolsConfig},
    diagnostics::history::Source,
    http, machine_info,
    session::Registry,
    session_tools::{self, Caller, ToolContext, ToolError, settle::SettleConfig},
    testkit::{self, Method, Seed, TestClient},
};
use canterlot_proto::worker::v1::{
    ControlUp, DiagnosticBatch, Heartbeat, MachineMetrics, control_down, control_up,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{disconnect, wire};

const MARKER: &str = "fixture_private_marker_7d51c";
const OTHER_MARKER: &str = "fixture_error_marker_9a02e";

fn tool_context(pool: &PgPool, registry: &Registry) -> ToolContext {
    ToolContext {
        memory: Default::default(),
        pool: pool.clone(),
        config: Arc::new(SessionToolsConfig::default()),
        limits: Arc::<LimitsConfig>::default(),
        settle: SettleConfig {
            idle_quiet: Duration::from_secs(5),
            idle_background_max: Duration::from_secs(15 * 60),
            nudge_enabled: true,
        },
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: Duration::from_secs(1800),
        routing_queue_horizon: Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: registry.clone(),
        shutdown: tokio_util::sync::CancellationToken::new(),
    }
}

async fn mcp_call(
    context: &ToolContext,
    seed: &Seed,
    tool: &str,
    arguments: Value,
) -> Result<Value, ToolError> {
    let caller = Caller {
        owner_id: seed.owner_id,
        conversation_id: seed.conversation_id,
        execution_id: Uuid::now_v7(),
        machine_id: seed.machine_id,
        call_id: Uuid::now_v7(),
    };
    session_tools::call(context, &caller, tool, arguments).await
}

async fn diagnostics(client: &TestClient, machine: Uuid, query: &str) -> Value {
    let response = client
        .send(
            Method::GET,
            &format!("/api/v1/machines/{machine}/diagnostics{query}"),
            None,
            None,
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    response.json()
}

async fn diagnostics_response(
    client: &TestClient,
    machine: Uuid,
    query: &str,
) -> testkit::TestResponse {
    client
        .send(
            Method::GET,
            &format!("/api/v1/machines/{machine}/diagnostics{query}"),
            None,
            None,
        )
        .await
}

fn codes(items: &Value) -> Vec<String> {
    items
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item["code"].as_str().expect("code").to_owned())
        .collect()
}

async fn new_owned_machine(pool: &PgPool, owner: Uuid) -> Seed {
    let machine_id = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'fixture-machine')")
        .bind(machine_id)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
        .bind(machine_id)
        .bind(wire::wire_credential(machine_id))
        .execute(pool)
        .await
        .unwrap();
    let conversation_id = testkit::seed_conversation(pool, owner, machine_id).await;
    Seed {
        owner_id: owner,
        machine_id,
        conversation_id,
    }
}

async fn send_heartbeat(peer: &mut wire::Client, seq: u64) {
    peer.tx
        .send(ControlUp {
            msg: Some(control_up::Msg::Heartbeat(Heartbeat {
                seq,
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    tokio::time::timeout(wire::WAIT, async {
        loop {
            let message = peer
                .stream
                .message()
                .await
                .expect("heartbeat stream transport")
                .expect("heartbeat stream still open");
            if matches!(
                message.msg,
                Some(control_down::Msg::HeartbeatAck(ack)) if ack.seq == seq
            ) {
                break;
            }
        }
    })
    .await
    .expect("heartbeat acknowledged");
}

async fn sample(pool: &PgPool, seed: &Seed, time_ms: u64) -> machine_info::MetricsOutcome {
    machine_info::apply_metrics(
        pool,
        seed.owner_id,
        seed.machine_id,
        &MachineMetrics {
            machine_time_ms: time_ms,
            cpu_cores: 2,
            cpu_permille: 420,
            mem_total_bytes: 4096,
            mem_available_bytes: 2048,
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn reader_explains_diagnostics_incident_filters_markers_and_paginates() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let machine = seed.machine_id;
    let journal = Uuid::now_v7();
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(&pool)
        .await
        .unwrap();

    sqlx::query(
        "update machines set cj_journal_id=$2, worker_version='1.2.3', reported_at=clock_timestamp(),
           capabilities=array['diagnostic_batches_v1',$3], os='linux', containment='process_group',
           missing_harnesses=$4 where id=$1",
    )
    .bind(machine)
    .bind(journal)
    .bind(MARKER)
    .bind(json!([{"id": "codex", "title": MARKER, "error": OTHER_MARKER}]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,installed_version)
         values($1,'claude_code','claude',$2,'1.0.0'),($1,$3,'claude',$2,'1.0.0')",
    )
    .bind(machine)
    .bind(MARKER)
    .bind(MARKER)
    .execute(&pool)
    .await
    .unwrap();
    let connection = Uuid::now_v7();
    sqlx::query(
        "insert into diagnostic_episodes(machine_id,connection_id,journal_id,restore_generation,authority,observer,opened_at,closed_at,close_reason)
         values($1,$2,$3,$4,gen_random_uuid(),gen_random_uuid(),
                clock_timestamp()-interval '30 minutes',clock_timestamp()-interval '29 minutes',$5)",
    )
    .bind(machine)
    .bind(connection)
    .bind(journal)
    .bind(restore)
    .bind(MARKER)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into diagnostic_episodes(machine_id,connection_id,journal_id,restore_generation,authority,observer,opened_at,coverage_lost_at)
         values($1,gen_random_uuid(),$2,$3,gen_random_uuid(),gen_random_uuid(),
                clock_timestamp()-interval '20 minutes',clock_timestamp()-interval '19 minutes')",
    )
    .bind(machine)
    .bind(journal)
    .bind(restore)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into diagnostic_facts(machine_id,code,occurrences,observed_at_ms,received_at,late)
         values
           ($1,'connected',1,0,clock_timestamp()-interval '6 minutes',false),
           ($1,$2,3,0,clock_timestamp()-interval '5 minutes',false),
           ($1,'journal_refused',2,0,clock_timestamp()-interval '4 minutes',true),
           ($1,'gap',4,0,clock_timestamp()-interval '3 minutes',false),
           ($1,'watch_observed',1,0,clock_timestamp()-interval '2 minutes',false)",
    )
    .bind(machine)
    .bind(MARKER)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,updated_at)
         values($1,$2,'cj',5,clock_timestamp()-interval '1 minute')",
    )
    .bind(machine)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into journal_stops(journal_id,machine_id,kind,seq,reason,stopped_at)
         values($1,$2,'cj',7,$3,clock_timestamp()-interval '4 minutes'),
                (gen_random_uuid(),$2,'sj',9,'storage_lost_data',clock_timestamp()-interval '3 minutes')",
    )
    .bind(journal)
    .bind(machine)
    .bind(MARKER)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into diagnostic_cursors(machine_id,restore_generation,journal_id,seq,accepted,lost)
         values($1,$2,$3,17,false,9),($1,$4,gen_random_uuid(),2,true,3)",
    )
    .bind(machine)
    .bind(restore)
    .bind(journal)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let tick: i64 =
        sqlx::query_scalar("select floor(extract(epoch from clock_timestamp()) * 1000)::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        sample(&pool, &seed, u64::try_from(tick).unwrap()).await,
        machine_info::MetricsOutcome::Stored
    );

    let first = diagnostics(&client, machine, "?limit=2").await;
    let text = first.to_string();
    let home_marker = format!("/{}/", "home");
    for marker in [MARKER, OTHER_MARKER, home_marker.as_str(), "fixture_secret"] {
        assert!(!text.contains(marker), "marker {marker} leaked: {text}");
    }
    assert_eq!(first["machine"]["id"], machine.to_string());
    assert_eq!(first["machine"]["role"], "worker");
    assert_eq!(first["versions"]["hub"], env!("CARGO_PKG_VERSION"));
    assert_eq!(first["versions"]["worker"]["value"], "1.2.3");
    assert_eq!(first["versions"]["worker"]["source"], "worker_report");
    let components = first["versions"]["components"].as_array().unwrap();
    assert_eq!(components.len(), 2);
    assert_eq!(components[0]["id"], "claude_code");
    assert_eq!(components[0]["status"], "installed");
    assert_eq!(components[0]["source"], "worker_report");
    assert_eq!(components[0]["installed_version"], "1.0.0");
    assert_eq!(components[1]["id"], "codex");
    assert_eq!(components[1]["status"], "missing");
    assert_eq!(components[1]["source"], "worker_report");
    assert!(components[1]["installed_version"].is_null());
    assert_eq!(first["capabilities"]["source"], "worker_report");
    assert_eq!(
        first["capabilities"]["items"],
        json!(["diagnostic_batches_v1"])
    );
    // В списке с закрытым словарём возможностей нет посторонней метки.
    assert_eq!(first["capabilities"]["filtered"], true);
    assert_eq!(first["connection"]["observed_closes"], 1);
    assert_eq!(first["connection"]["coverage_lost"], 1);
    assert_eq!(first["journals"]["cj"]["state"], "stopped");
    assert_eq!(first["journals"]["cj"]["committed_seq"], 5);
    let stops = first["journals"]["stops"].as_array().unwrap();
    assert_eq!(stops.len(), 2);
    assert!(stops.iter().any(|stop| stop["reason"] == "unknown_reason"));
    assert!(
        stops
            .iter()
            .any(|stop| stop["reason"] == "storage_lost_data")
    );
    assert_eq!(first["sync"]["lost_total"], 12);
    assert_eq!(first["sync"]["lost_current"], 9);
    assert!(
        first["sync"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["current"] == true && row["last_seq"] == 17 && row["lost"] == 9)
    );
    assert_eq!(first["metrics"]["state"], "fresh");
    assert_eq!(first["metrics"]["stale"], false);
    assert_eq!(first["metrics"]["invalidated"], false);
    assert!(first["metrics"]["observed_at"].is_string());
    assert!(first["metrics"]["received_at"].is_string());
    assert!(first["heartbeat"]["age_ms"].is_null());
    assert_eq!(first["heartbeat"]["certainty"], "unknown");
    assert_eq!(first["excerpts"].as_array().unwrap().len(), 5);
    assert!(
        first["excerpts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["code"] == "unknown_reason" && row["occurrences"] == 3)
    );
    let config = &first["configuration"];
    assert_eq!(config["source"], "hub_metadata");
    assert_eq!(config["read_only"], true);
    assert_eq!(config["report"], "reported");
    let diagnostics_check = config["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "diagnostics")
        .unwrap();
    assert_eq!(diagnostics_check["status"], "applies");
    let mcp_check = config["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "mcp_servers")
        .unwrap();
    assert_eq!(mcp_check["status"], "does_not_apply");
    let plan = config["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["harness"] == "claude_code")
        .unwrap();
    assert_eq!(plan["status"], "applies");
    let missing = config["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["harness"] == "codex")
        .unwrap();
    assert_eq!(missing["status"], "does_not_apply");
    assert_eq!(missing["reason"], "missing");

    // Хронология листается без повторов и по неподделываемому продолжению.
    let first_cursor = first["chronology"]["next_cursor"]
        .as_str()
        .expect("multi-page fixture has a continuation")
        .to_owned();
    let mut seen: Vec<Value> = first["chronology"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| json!([item["code"], item["observed_at"], item["received_at"]]))
        .collect();
    let page_one = seen.len();
    let mut page = first;
    let mut guard = 0;
    while let Some(cursor) = page["chronology"]["next_cursor"].as_str() {
        assert!(guard < 20, "pagination loop");
        guard += 1;
        let query = format!("?limit=2&cursor={cursor}");
        let next = diagnostics(&client, machine, &query).await;
        let next_text = next.to_string();
        assert!(!next_text.contains(MARKER));
        for item in next["chronology"]["items"].as_array().unwrap() {
            let key = json!([item["code"], item["observed_at"], item["received_at"]]);
            assert!(!seen.contains(&key), "duplicate chronology item {key}");
            seen.push(key);
        }
        page = next;
    }
    assert!(
        seen.len() >= page_one + 5,
        "missing chronology history after page one"
    );

    // Курсор привязан к машине; чужой или неверный — статическая ошибка без метки.
    let other = new_owned_machine(&pool, seed.owner_id).await;
    let foreign_cursor = diagnostics_response(
        &client,
        other.machine_id,
        &format!("?cursor={first_cursor}"),
    )
    .await;
    assert_eq!(foreign_cursor.status.as_u16(), 400);
    assert!(!String::from_utf8_lossy(&foreign_cursor.body).contains(MARKER));
    let tampered = diagnostics_response(&client, machine, &format!("?cursor={OTHER_MARKER}")).await;
    assert_eq!(tampered.status.as_u16(), 400);
    assert!(!String::from_utf8_lossy(&tampered.body).contains(OTHER_MARKER));
    for query in ["?limit=0", "?limit=51", "?unknown=1"] {
        let response = diagnostics_response(&client, machine, query).await;
        assert_eq!(response.status.as_u16(), 400, "{query}");
        assert!(!String::from_utf8_lossy(&response.body).contains(MARKER));
    }
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn reader_parity_online_after_disconnect_and_after_restart_separates_times() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let context = tool_context(&pool, &hub.registry);
    let journal = Uuid::now_v7();
    let mut peer = wire::connect_with(&hub, &seed, journal, &["diagnostic_batches_v1"], 1000).await;

    let source = Source::fixture(
        seed.machine_id,
        hub.installation.restore_generation,
        journal,
        peer.connection,
        wire::wire_credential(seed.machine_id),
    );
    let batch = DiagnosticBatch {
        connection_id: peer.connection.to_string(),
        origin: peer.connection.to_string(),
        seq: 1,
        code: 1,
        count: 1,
        lost: 0,
        observed_at_ms: u64::try_from(Utc::now().timestamp_millis()).unwrap(),
    };
    assert!(source.ingest(&pool, &batch).await.unwrap().accepted);
    // Регистрация даёт живой канал и согласованные возможности, но ещё не heartbeat.
    let before_heartbeat = diagnostics(&client, seed.machine_id, "?limit=50").await;
    assert_eq!(before_heartbeat["connection"]["live_presence"], "present");
    assert_eq!(
        before_heartbeat["capabilities"]["source"],
        "live_connection"
    );
    assert!(before_heartbeat["heartbeat"]["age_ms"].is_null());
    assert_eq!(before_heartbeat["heartbeat"]["certainty"], "unknown");
    assert_eq!(before_heartbeat["heartbeat"]["source"], "none");
    send_heartbeat(&mut peer, 11).await;
    let after_heartbeat = diagnostics(&client, seed.machine_id, "?limit=50").await;
    assert!(after_heartbeat["heartbeat"]["age_ms"].is_number());
    assert_eq!(after_heartbeat["heartbeat"]["certainty"], "observed");
    assert_eq!(after_heartbeat["heartbeat"]["source"], "hub_registry");
    let heartbeat_age_before_metrics = after_heartbeat["heartbeat"]["age_ms"]
        .as_u64()
        .expect("heartbeat age");
    let tick: i64 =
        sqlx::query_scalar("select floor(extract(epoch from clock_timestamp()) * 1000)::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        sample(&pool, &seed, u64::try_from(tick).unwrap()).await,
        machine_info::MetricsOutcome::Stored
    );

    let http_online = diagnostics(&client, seed.machine_id, "?limit=50").await;
    let mcp_online = mcp_call(
        &context,
        &seed,
        "machines.diagnostics",
        json!({"limit": 50}),
    )
    .await
    .unwrap();
    assert!(
        http_online["heartbeat"]["age_ms"]
            .as_u64()
            .is_some_and(|age| age >= heartbeat_age_before_metrics),
        "metrics must not reset heartbeat age"
    );
    assert_eq!(http_online["capabilities"], mcp_online["capabilities"]);
    assert_eq!(http_online["versions"], mcp_online["versions"]);
    assert_eq!(
        http_online["connection"]["availability"],
        mcp_online["connection"]["availability"]
    );
    assert_eq!(http_online["connection"]["live_presence"], "present");
    assert_eq!(
        http_online["metrics"]["observed_at"],
        mcp_online["metrics"]["observed_at"]
    );
    assert_eq!(
        http_online["metrics"]["received_at"],
        mcp_online["metrics"]["received_at"]
    );
    assert_eq!(
        http_online["chronology"]["items"],
        mcp_online["chronology"]["items"]
    );
    assert_eq!(
        http_online["configuration"]["checks"],
        mcp_online["configuration"]["checks"]
    );
    assert_eq!(
        http_online["configuration"]["harnesses"],
        mcp_online["configuration"]["harnesses"]
    );
    assert_eq!(http_online["capabilities"]["source"], "live_connection");
    assert_eq!(
        http_online["capabilities"]["items"],
        json!(["diagnostic_batches_v1"])
    );
    let config_http = http_online["configuration"].clone();
    let config_mcp = mcp_call(&context, &seed, "machines.config_preflight", json!({}))
        .await
        .unwrap();
    assert_eq!(config_http["checks"], config_mcp["configuration"]["checks"]);
    assert_eq!(
        config_http["harnesses"],
        config_mcp["configuration"]["harnesses"]
    );
    assert_eq!(config_mcp["configuration"]["read_only"], true);
    assert_eq!(config_mcp["configuration"]["source"], "hub_metadata");

    // Пустой согласованный набор не превращается в прежний каталог.
    let empty_machine = new_owned_machine(&pool, seed.owner_id).await;
    let empty_journal = Uuid::now_v7();
    let empty_peer = wire::connect_with(&hub, &empty_machine, empty_journal, &[], 1000).await;
    let empty_view = diagnostics(&client, empty_machine.machine_id, "").await;
    assert_eq!(empty_view["capabilities"]["source"], "live_connection");
    assert_eq!(empty_view["capabilities"]["items"], json!([]));
    assert_eq!(empty_view["capabilities"]["explicit_empty"], true);
    assert_eq!(empty_view["connection"]["observed_opens"], 0);
    source.close(&pool, "transport_error").await.unwrap();
    disconnect(empty_peer).await;
    disconnect(peer).await;

    // После живого обрыва причина наблюдаема, но новая «запись об обрыве» не выдумывается.
    let offline = diagnostics(&client, seed.machine_id, "?limit=50").await;
    assert_eq!(offline["connection"]["observed_closes"], 1);
    assert_eq!(offline["connection"]["live_presence"], "absent");
    assert!(offline["heartbeat"]["age_ms"].is_null());
    assert_eq!(offline["heartbeat"]["certainty"], "unknown");
    let closed_reason = offline["chronology"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["code"] == "connection_closed")
        .and_then(|item| item["reason"].as_str());
    assert_eq!(closed_reason, Some("transport_error"));
    let closed_facts: i64 = sqlx::query_scalar(
        "select count(*) from diagnostic_facts where machine_id=$1 and code='connection_closed'",
    )
    .bind(seed.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(closed_facts, 0);
    // Нулевая отметка времени не заменяется временем приёма.
    assert_eq!(
        sample(&pool, &seed, 0).await,
        machine_info::MetricsOutcome::Stored
    );
    let zero = diagnostics(&client, seed.machine_id, "").await;
    assert!(zero["metrics"]["observed_at"].is_null());
    assert!(zero["metrics"]["received_at"].is_string());
    assert!(zero["metrics"]["observed_age_ms"].is_null());
    assert!(zero["metrics"]["received_age_ms"].is_number());
    assert_eq!(zero["metrics"]["state"], "unknown_time");
    assert_eq!(zero["metrics"]["stale"], true);

    // Задержанная выборка: возраст наблюдения и приёма различаются; старый замер не свеж.
    sqlx::query(
        "update machine_metrics set observed_at=clock_timestamp()-interval '10 minutes',
           received_at=clock_timestamp()-interval '9 minutes', invalidated=false where machine_id=$1",
    )
    .bind(seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    // Отчёт остаётся на хабе и переживает рестарт.
    let report = canterlot_proto::worker::v1::MachineReport {
        worker_version: "9.8.7".into(),
        ..Default::default()
    };
    machine_info::apply_report_with_capabilities(
        &pool,
        seed.owner_id,
        seed.machine_id,
        &report,
        &["diagnostic_batches_v1".to_owned()],
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let disconnected_before: Option<DateTime<Utc>> =
        sqlx::query_scalar("select disconnected_at from machines where id=$1")
            .bind(seed.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();

    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
    let restarted = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let restarted_client = TestClient::in_process(http::router(restarted.app().clone())).as_owner();
    let restarted_context = tool_context(&pool, &restarted.registry);
    let http_restart = diagnostics(&restarted_client, seed.machine_id, "?limit=50").await;
    let mcp_restart = mcp_call(
        &restarted_context,
        &seed,
        "machines.diagnostics",
        json!({"limit": 50}),
    )
    .await
    .unwrap();
    let disconnected_after: Option<DateTime<Utc>> =
        sqlx::query_scalar("select disconnected_at from machines where id=$1")
            .bind(seed.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(disconnected_after, disconnected_before);
    assert_eq!(http_restart["capabilities"]["source"], "worker_report");
    assert!(
        http_restart["capabilities"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == "diagnostic_batches_v1")
    );
    assert_eq!(http_restart["versions"]["worker"]["value"], "9.8.7");
    assert_eq!(
        http_restart["versions"]["worker"]["source"],
        "worker_report"
    );
    assert!(http_restart["metrics"]["observed_age_ms"].as_u64().unwrap() >= 9 * 60_000);
    assert!(http_restart["metrics"]["received_age_ms"].as_u64().unwrap() < 10 * 60_000);
    assert_eq!(http_restart["metrics"]["stale"], true);
    assert!(matches!(
        http_restart["metrics"]["state"].as_str(),
        Some("stale" | "invalidated")
    ));
    assert!(http_restart["heartbeat"]["age_ms"].is_null());
    assert_eq!(http_restart["heartbeat"]["certainty"], "unknown");
    assert_eq!(http_restart["capabilities"], mcp_restart["capabilities"]);
    assert_eq!(http_restart["versions"], mcp_restart["versions"]);
    assert_eq!(
        http_restart["metrics"]["observed_at"],
        mcp_restart["metrics"]["observed_at"]
    );
    assert_eq!(
        http_restart["metrics"]["received_at"],
        mcp_restart["metrics"]["received_at"]
    );
    assert_eq!(
        http_restart["chronology"]["items"],
        mcp_restart["chronology"]["items"]
    );
    assert_eq!(
        http_restart["configuration"]["checks"],
        mcp_restart["configuration"]["checks"]
    );
    // Восстановление: та же машина с прежним журналом открывает новое соединение.
    let mut recovered_peer =
        wire::connect_with(&restarted, &seed, journal, &["diagnostic_batches_v1"], 1000).await;
    let fresh_tick: i64 =
        sqlx::query_scalar("select floor(extract(epoch from clock_timestamp()) * 1000)::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        sample(&pool, &seed, u64::try_from(fresh_tick).unwrap()).await,
        machine_info::MetricsOutcome::Stored
    );
    let recovered_before_heartbeat =
        diagnostics(&restarted_client, seed.machine_id, "?limit=50").await;
    assert_eq!(
        recovered_before_heartbeat["connection"]["live_presence"],
        "present"
    );
    assert_eq!(
        recovered_before_heartbeat["capabilities"]["source"],
        "live_connection"
    );
    assert!(recovered_before_heartbeat["heartbeat"]["age_ms"].is_null());
    assert_eq!(
        recovered_before_heartbeat["heartbeat"]["certainty"],
        "unknown"
    );
    send_heartbeat(&mut recovered_peer, 21).await;
    let recovered = diagnostics(&restarted_client, seed.machine_id, "?limit=50").await;
    assert_eq!(recovered["connection"]["live_presence"], "present");
    assert_eq!(recovered["capabilities"]["source"], "live_connection");
    assert!(recovered["heartbeat"]["age_ms"].is_number());
    assert_eq!(recovered["heartbeat"]["certainty"], "observed");
    assert_eq!(recovered["metrics"]["state"], "fresh");
    assert_eq!(recovered["metrics"]["stale"], false);
    disconnect(recovered_peer).await;
    restarted.shutdown.send(()).unwrap();
    restarted.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn reader_mcp_permissions_role_scope_and_preflight_unknown_evidence() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let context = tool_context(&pool, &hub.registry);

    // Без отчёта воркера применимость конфигурации честно неизвестна.
    let unknown = diagnostics(&client, seed.machine_id, "").await;
    assert_eq!(unknown["configuration"]["report"], "not_reported");
    assert!(
        unknown["configuration"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|check| {
                if check["check"] == "remote_work" {
                    check["status"] == "does_not_apply" && check["reason"] == "owner_disabled"
                } else {
                    check["status"] == "unknown"
                }
            })
    );
    assert!(unknown["versions"]["worker"]["value"].is_null());
    assert_eq!(unknown["versions"]["worker"]["source"], "none");
    assert!(!unknown["capabilities"]["explicit_empty"].as_bool().unwrap());
    assert_eq!(unknown["capabilities"]["source"], "none");
    assert_eq!(unknown["metrics"]["state"], "missing");
    assert_eq!(unknown["metrics"]["stale"], true);
    assert!(unknown["metrics"]["observed_at"].is_null());
    assert!(unknown["metrics"]["received_at"].is_null());

    sqlx::query(
        "update machines set reported_at=clock_timestamp(), capabilities=array['diagnostic_batches_v1'],
           accepts_remote_work=false, worker_version='2.0.0' where id=$1",
    )
    .bind(seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,installed_version)
         values($1,'codex','codex','Codex','0.9.0')",
    )
    .bind(seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let known = diagnostics(&client, seed.machine_id, "").await;
    let check = |name: &str| {
        known["configuration"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["check"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(check("diagnostics")["status"], "applies");
    assert_eq!(check("mcp_servers")["status"], "does_not_apply");
    assert_eq!(check("remote_work")["status"], "does_not_apply");
    assert_eq!(check("remote_work")["reason"], "owner_disabled");
    let codex = known["configuration"]["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["harness"] == "codex")
        .unwrap();
    assert_eq!(codex["status"], "applies");
    assert_eq!(codex["installed_version"], "0.9.0");

    // Чужая машина неотличима от несуществующей; маркер не повторяется в ответе и ошибке.
    let foreign = testkit::seed(&pool).await;
    let foreign_http = diagnostics_response(&client, foreign.machine_id, "").await;
    assert_eq!(foreign_http.status.as_u16(), 404);
    assert!(!String::from_utf8_lossy(&foreign_http.body).contains(MARKER));
    let denied = mcp_call(
        &context,
        &seed,
        "machines.diagnostics",
        json!({"machine": foreign.machine_id.to_string()}),
    )
    .await
    .expect_err("foreign machine must not be readable");
    assert!(matches!(
        denied.code.as_str(),
        "machine_not_found" | "not_found"
    ));
    assert!(!denied.message.contains(&foreign.machine_id.to_string()));
    assert!(!denied.text().contains(&foreign.machine_id.to_string()));
    assert!(!denied.text().contains(MARKER));

    // Нейзвестное имя машины не эхом возвращает введённую метку.
    let bad_name = mcp_call(
        &context,
        &seed,
        "machines.config_preflight",
        json!({"machine": MARKER}),
    )
    .await
    .expect_err("unknown machine must be refused");
    assert!(matches!(
        bad_name.code.as_str(),
        "machine_not_found" | "not_found"
    ));
    assert!(!bad_name.text().contains(MARKER));
    assert!(!bad_name.message.contains(MARKER));

    // Режим только чтения разрешён: инструмент ничего не меняет.
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    let read_only = mcp_call(&context, &seed, "machines.diagnostics", json!({}))
        .await
        .unwrap();
    assert_eq!(read_only["machine"]["id"], seed.machine_id.to_string());

    // Собственный раннер несущей виден, как и в runners_list; машинный инструмент только читает.
    sqlx::query(
        "update machines set role='worker', is_carrier=true, availability='available' where id=$1",
    )
    .bind(seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let runner = new_owned_machine(&pool, seed.owner_id).await;
    sqlx::query(
        "update machines set role='runner', parent_machine_id=$2, root_dir='/srv/runner', is_carrier=false where id=$1",
    )
    .bind(runner.machine_id)
    .bind(seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let runner_view = mcp_call(
        &context,
        &seed,
        "machines.diagnostics",
        json!({"machine": runner.machine_id.to_string()}),
    )
    .await
    .unwrap();
    assert_eq!(runner_view["machine"]["role"], "runner");
    assert_eq!(runner_view["configuration"]["report"], "not_reported");

    // Другой владелец не видит чужой раннер.
    let other_owner = testkit::seed(&pool).await;
    let denied_runner = mcp_call(
        &tool_context(&pool, &hub.registry),
        &other_owner,
        "machines.diagnostics",
        json!({"machine": runner.machine_id.to_string()}),
    )
    .await
    .expect_err("foreign runner must not be readable");
    assert!(matches!(
        denied_runner.code.as_str(),
        "machine_not_found" | "not_found"
    ));

    // Испорченные аргументы называют только поле, но не значение.
    let bad_arg = mcp_call(
        &context,
        &seed,
        "machines.diagnostics",
        json!({"limit": 0, "cursor": MARKER}),
    )
    .await
    .expect_err("invalid page must be refused");
    assert_eq!(bad_arg.code.as_str(), "invalid_arguments");
    assert!(!bad_arg.text().contains(MARKER));
    let mut unknown_arguments = serde_json::Map::new();
    unknown_arguments.insert(MARKER.to_owned(), json!(1));
    let unknown_arg = mcp_call(
        &context,
        &seed,
        "machines.diagnostics",
        Value::Object(unknown_arguments),
    )
    .await
    .expect_err("unknown argument must be refused");
    assert_eq!(unknown_arg.code.as_str(), "invalid_arguments");
    assert!(!unknown_arg.text().contains(MARKER));
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn reader_filters_retention_window_and_keeps_gap_cursor_after_eviction() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let machine = seed.machine_id;
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(&pool)
        .await
        .unwrap();
    let journal = Uuid::now_v7();
    sqlx::query("update machines set cj_journal_id=$2 where id=$1")
        .bind(machine)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into diagnostic_facts(machine_id,code,occurrences,observed_at_ms,received_at,late)
         values
           ($1,'journal_refused',1,0,clock_timestamp()-interval '8 days',false),
           ($1,'connected',1,0,clock_timestamp()-interval '1 minute',false),
           ($1,'journal_withheld',2,0,clock_timestamp()-interval '2 minutes',false)",
    )
    .bind(machine)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into diagnostic_episodes(machine_id,connection_id,journal_id,restore_generation,authority,observer,opened_at,closed_at,close_reason)
         values($1,gen_random_uuid(),$2,$3,gen_random_uuid(),gen_random_uuid(),
                clock_timestamp()-interval '8 days',clock_timestamp()-interval '8 days','transport_error')",
    )
    .bind(machine)
    .bind(journal)
    .bind(restore)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into diagnostic_cursors(machine_id,restore_generation,journal_id,seq,accepted,lost)
         values($1,$2,$3,42,true,11)",
    )
    .bind(machine)
    .bind(restore)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    let view = diagnostics(&client, machine, "?limit=50").await;
    let timeline_codes = codes(&view["chronology"]["items"]);
    assert!(timeline_codes.contains(&"connected".to_owned()));
    assert!(timeline_codes.contains(&"journal_withheld".to_owned()));
    assert!(!timeline_codes.contains(&"journal_refused".to_owned()));
    assert!(!timeline_codes.contains(&"connection_closed".to_owned()));
    assert_eq!(view["connection"]["observed_closes"], 0);
    assert_eq!(view["sync"]["lost_total"], 11);
    assert_eq!(view["sync"]["lost_current"], 11);
    let excerpts = view["excerpts"].as_array().unwrap();
    assert!(excerpts.iter().all(|row| row["code"] != "journal_refused"));
    assert!(
        excerpts
            .iter()
            .any(|row| row["code"] == "journal_withheld" && row["occurrences"] == 2)
    );
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn reader_keeps_observed_and_received_and_delayed_excerpts_unambiguous() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let machine = seed.machine_id;
    let now_ms: i64 =
        sqlx::query_scalar("select floor(extract(epoch from clock_timestamp()) * 1000)::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "insert into diagnostic_facts(machine_id,code,occurrences,observed_at_ms,received_at,late)
         values
           ($1,'connected',1,$2,clock_timestamp(),false),
           ($1,'journal_withheld',1,0,clock_timestamp(),false),
           ($1,'gap',3,0,clock_timestamp(),false)",
    )
    .bind(machine)
    .bind(now_ms - 5_000)
    .execute(&pool)
    .await
    .unwrap();
    let view = diagnostics(&client, machine, "?limit=50").await;
    let items = view["chronology"]["items"].as_array().unwrap();
    let connected = items
        .iter()
        .find(|item| item["code"] == "connected")
        .unwrap();
    assert!(connected["observed_at"].is_string());
    assert!(connected["received_at"].is_string());
    assert!(connected["observed_at_ms"].is_number());
    assert_eq!(connected["certainty"], "reported");
    assert_eq!(connected["source"], "worker_batch");
    assert!(connected["delay_ms"].as_i64().unwrap() >= 4_000);
    let withheld = items
        .iter()
        .find(|item| item["code"] == "journal_withheld")
        .unwrap();
    assert!(withheld["observed_at"].is_null());
    assert!(withheld["observed_at_ms"].is_null());
    assert!(withheld["received_at"].is_string());
    assert_eq!(withheld["inference"], "observation_time_missing");
    let gap = items.iter().find(|item| item["code"] == "gap").unwrap();
    assert!(gap["observed_at"].is_null());
    assert_eq!(gap["inference"], "observation_time_missing");
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn reader_rejects_future_at_receipt_even_after_clock_catches_up() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let context = tool_context(&pool, &hub.registry);
    assert_eq!(
        sample(&pool, &seed, 0).await,
        machine_info::MetricsOutcome::Stored
    );
    // Старая запись после задержки чтения. Часы уже догнали ошибочную отметку.
    let tick: i64 = sqlx::query_scalar(
        "update machine_metrics set observed_at=statement_timestamp(),
         received_at=statement_timestamp()-interval '2 minutes',
         machine_time_ms=floor(extract(epoch from statement_timestamp())*1000)::bigint
         where machine_id=$1 returning machine_time_ms",
    )
    .bind(seed.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let http = diagnostics(&client, seed.machine_id, "").await;
    let mcp = mcp_call(&context, &seed, "machines.diagnostics", json!({}))
        .await
        .unwrap();
    for view in [http, mcp] {
        let metrics = &view["metrics"];
        assert_eq!(metrics["state"], "unknown_time");
        assert_eq!(metrics["stale"], true);
        assert!(metrics["observed_at"].is_null());
        assert!(metrics["observed_age_ms"].is_null());
        assert!(metrics["received_age_ms"].is_number());
    }
    let snapshot = canterlot_hub::snapshot::machines(&pool, seed.owner_id)
        .await
        .unwrap();
    assert!(snapshot.data.items[0].metrics.as_ref().unwrap()["observed_at"].is_null());
    let mut conn = pool.acquire().await.unwrap();
    let headroom = session_tools::routing::machine_headroom(
        &mut conn,
        seed.machine_id,
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    assert!(headroom.stale);
    assert!(headroom.observed_at.is_none());
    drop(conn);
    assert_eq!(
        sample(&pool, &seed, u64::try_from(tick - 1000).unwrap()).await,
        machine_info::MetricsOutcome::Stored
    );
    let recovered = diagnostics(&client, seed.machine_id, "").await;
    assert_eq!(recovered["metrics"]["state"], "fresh");
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn reader_uses_configured_threshold_consistently_and_exposes_it() {
    let pool = canterlot_hub::testkit::db().await;
    let machines = canterlot_hub::config::MachinesConfig {
        metrics_stale_after: Duration::from_secs(7),
        ..Default::default()
    };
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        testkit::TestHubOptions {
            http: Some(testkit::test_http_config()),
            machines,
            ..Default::default()
        },
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let context = tool_context(&pool, &hub.registry);
    let now_ms: i64 =
        sqlx::query_scalar("select floor(extract(epoch from clock_timestamp()) * 1000)::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        sample(&pool, &seed, u64::try_from(now_ms - 5_000).unwrap()).await,
        machine_info::MetricsOutcome::Stored
    );
    let fresh_http = diagnostics(&client, seed.machine_id, "").await;
    let fresh_mcp = mcp_call(&context, &seed, "machines.diagnostics", json!({}))
        .await
        .unwrap();
    assert_eq!(fresh_http["metrics"]["stale_after_ms"], 7_000);
    assert_eq!(fresh_mcp["metrics"]["stale_after_ms"], 7_000);
    assert_eq!(fresh_http["metrics"]["state"], "fresh");
    assert_eq!(fresh_mcp["metrics"]["state"], "fresh");
    assert_eq!(fresh_http["metrics"]["stale"], false);
    assert_eq!(fresh_mcp["metrics"]["stale"], false);
    sqlx::query(
        "update machine_metrics set observed_at=clock_timestamp()-interval '8 seconds' where machine_id=$1",
    )
    .bind(seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let stale_http = diagnostics(&client, seed.machine_id, "").await;
    let stale_mcp = mcp_call(&context, &seed, "machines.diagnostics", json!({}))
        .await
        .unwrap();
    assert_eq!(stale_http["metrics"]["stale_after_ms"], 7_000);
    assert_eq!(stale_mcp["metrics"]["stale_after_ms"], 7_000);
    assert_eq!(stale_http["metrics"]["state"], "stale");
    assert_eq!(stale_mcp["metrics"]["state"], "stale");
    assert_eq!(stale_http["metrics"]["stale"], true);
    assert_eq!(stale_mcp["metrics"]["stale"], true);
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn reader_keeps_filtered_capabilities_distinct_and_rejects_marker_versions() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let machine = seed.machine_id;
    sqlx::query(
        "update machines set reported_at=clock_timestamp(),worker_version=$2,
           capabilities=array[$3] where id=$1",
    )
    .bind(machine)
    .bind("fixture_worker_marker")
    .bind("fixture_capability_marker")
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,installed_version,min_version,latest_version)
         values($1,'claude_code','claude','Claude','1.0.0','1.0.0','1.0.0')
         on conflict(machine_id,harness) do update set
           installed_version=excluded.installed_version,
           min_version=excluded.min_version,
           latest_version=excluded.latest_version",
    )
    .bind(machine)
    .execute(&pool)
    .await
    .unwrap();
    let unknown_only = diagnostics(&client, machine, "").await;
    assert_eq!(unknown_only["capabilities"]["source"], "worker_report");
    assert_eq!(unknown_only["capabilities"]["items"], json!([]));
    assert_eq!(unknown_only["capabilities"]["explicit_empty"], false);
    assert_eq!(unknown_only["capabilities"]["filtered"], true);
    assert!(!unknown_only.to_string().contains("fixture_worker_marker"));
    assert!(
        !unknown_only
            .to_string()
            .contains("fixture_capability_marker")
    );

    sqlx::query("update machines set capabilities=array['diagnostic_batches_v1',$2] where id=$1")
        .bind(machine)
        .bind("fixture_capability_marker")
        .execute(&pool)
        .await
        .unwrap();
    let mixed = diagnostics(&client, machine, "").await;
    assert_eq!(
        mixed["capabilities"]["items"],
        json!(["diagnostic_batches_v1"])
    );
    assert_eq!(mixed["capabilities"]["explicit_empty"], false);
    assert_eq!(mixed["capabilities"]["filtered"], true);

    sqlx::query("update machines set capabilities='{}' where id=$1")
        .bind(machine)
        .execute(&pool)
        .await
        .unwrap();
    let empty = diagnostics(&client, machine, "").await;
    assert_eq!(empty["capabilities"]["items"], json!([]));
    assert_eq!(empty["capabilities"]["explicit_empty"], true);
    assert_eq!(empty["capabilities"]["filtered"], false);

    for kept in ["1.2.3", "2.1.311-rc.1", "0.177.4", "1.83.0-beta.2"] {
        sqlx::query("update machines set worker_version=$2 where id=$1")
            .bind(machine)
            .bind(kept)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "update machine_harnesses set installed_version=$2,min_version=$2,latest_version=$2
             where machine_id=$1 and harness='claude_code'",
        )
        .bind(machine)
        .bind(kept)
        .execute(&pool)
        .await
        .unwrap();
        let view = diagnostics(&client, machine, "").await;
        assert_eq!(view["versions"]["worker"]["value"], kept, "{kept}");
        let component = view["versions"]["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "claude_code")
            .unwrap();
        assert_eq!(component["installed_version"], kept, "{kept}");
        assert_eq!(component["min_version"], kept, "{kept}");
        assert_eq!(component["latest_version"], kept, "{kept}");
        let harness = view["configuration"]["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["harness"] == "claude_code")
            .unwrap();
        assert_eq!(harness["installed_version"], kept, "{kept}");
    }
    for rejected in [
        "test",
        "marker",
        "fixture",
        "1.2",
        "1.2.3.4",
        "1.2.3-private-marker",
        "1.2.3-queued",
        "1.2.3+build.1",
        "v1.2.3",
        "1.2.3_fixture",
    ] {
        sqlx::query("update machines set worker_version=$2 where id=$1")
            .bind(machine)
            .bind(rejected)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "update machine_harnesses set installed_version=$2,min_version=$2,latest_version=$2
             where machine_id=$1 and harness='claude_code'",
        )
        .bind(machine)
        .bind(rejected)
        .execute(&pool)
        .await
        .unwrap();
        let view = diagnostics(&client, machine, "").await;
        assert!(view["versions"]["worker"]["value"].is_null(), "{rejected}");
        let component = view["versions"]["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "claude_code")
            .unwrap();
        assert!(component["installed_version"].is_null(), "{rejected}");
        assert!(component["min_version"].is_null(), "{rejected}");
        assert!(component["latest_version"].is_null(), "{rejected}");
        let harness = view["configuration"]["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["harness"] == "claude_code")
            .unwrap();
        assert!(harness["installed_version"].is_null(), "{rejected}");
        if rejected.contains("fixture") || rejected.contains("marker") {
            assert!(!view.to_string().contains(rejected), "leaked {rejected}");
        }
    }
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn journals_summary_uses_current_identity_and_unbounded_stop_state() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let machine = seed.machine_id;
    let old_journal = Uuid::now_v7();
    let current_journal = Uuid::now_v7();
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq)
         values($1,$2,'cj',4242)",
    )
    .bind(machine)
    .bind(old_journal)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("update machines set cj_journal_id=$2 where id=$1")
        .bind(machine)
        .bind(current_journal)
        .execute(&pool)
        .await
        .unwrap();
    let moved = diagnostics(&client, machine, "").await;
    assert_eq!(moved["journals"]["cj"]["state"], "open");
    assert!(moved["journals"]["cj"]["committed_seq"].is_null());
    assert!(moved["journals"]["cj"]["updated_at"].is_null());
    assert!(!moved["journals"]["cj"].to_string().contains("4242"));

    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq)
         values($1,$2,'cj',3)",
    )
    .bind(machine)
    .bind(current_journal)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into journal_stops(journal_id,machine_id,kind,seq,reason,stopped_at)
         values($1,$2,'cj',2,'invalid_record',clock_timestamp()-interval '3 minutes')",
    )
    .bind(current_journal)
    .bind(machine)
    .execute(&pool)
    .await
    .unwrap();
    let passed = diagnostics(&client, machine, "").await;
    assert_eq!(passed["journals"]["cj"]["state"], "open");
    assert_eq!(passed["journals"]["cj"]["committed_seq"], 3);

    sqlx::query("update journal_stops set seq=4 where journal_id=$1")
        .bind(current_journal)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into journal_stops(journal_id,machine_id,kind,seq,reason,stopped_at)
         select gen_random_uuid(),$1,'sj',1,'invalid_record',
                clock_timestamp()-interval '90 seconds'+make_interval(secs=>g)
         from generate_series(1,25) g",
    )
    .bind(machine)
    .execute(&pool)
    .await
    .unwrap();
    let hidden = diagnostics(&client, machine, "").await;
    assert_eq!(hidden["journals"]["cj"]["state"], "stopped");
    assert_eq!(hidden["journals"]["stops_truncated"], true);
    let shown = hidden["journals"]["stops"].as_array().unwrap();
    assert_eq!(shown.len(), 20);
    assert!(shown.iter().all(|stop| stop["journal"] == "sj"));

    sqlx::query("update journal_stops set reason='storage_lost_data' where journal_id=$1")
        .bind(current_journal)
        .execute(&pool)
        .await
        .unwrap();
    let sealed = diagnostics(&client, machine, "").await;
    assert_eq!(sealed["journals"]["cj"]["state"], "sealed");

    sqlx::query("update journal_cursors set discarded=true where journal_id=$1")
        .bind(current_journal)
        .execute(&pool)
        .await
        .unwrap();
    let discarded = diagnostics(&client, machine, "").await;
    assert_eq!(discarded["journals"]["cj"]["state"], "discarded");
    assert_eq!(discarded["journals"]["cj"]["committed_seq"], 3);
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}
