use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    events::{self, NewEvent, Scope},
    http::{self, AppState},
    session_tools::{self, Caller, ToolContext, settle::SettleConfig},
    testkit::{self, TestClient},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

use crate::support::locks;

#[derive(Clone, Copy)]
enum Read {
    Full,
    Pair,
    Report,
    Snapshot,
}

async fn check(pool: PgPool, read: Read) {
    let request_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let (deps, _dir) =
        testkit::test_app_deps(request_pool.clone(), testkit::test_http_config(), None).await;
    let owner_id = deps.installation.owner_id;
    let state = AppState::new(deps);
    let context = ToolContext {
        pool: request_pool,
        memory: state.memory.clone(),
        config: state.session_tools.clone().into(),
        limits: state.limits.clone(),
        settle: SettleConfig {
            idle_quiet: Duration::from_secs(5),
            idle_background_max: Duration::from_secs(900),
            nudge_enabled: true,
        },
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: state.routing_enabled,
        routing_stale: state.routing_stale,
        routing_queue_horizon: state.routing_queue_horizon,
        spawn_queue: state.spawn_queue.clone().into(),
        guards: state.guards.clone().into(),
        dispatcher: None,
        cloud: None,
        registry: state.registry.clone(),
        shutdown: state.shutdown.clone(),
    };
    let client = TestClient::in_process(http::router(state)).as_owner();
    let machine_id = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'test')")
        .bind(machine_id)
        .bind(owner_id)
        .execute(&pool)
        .await
        .unwrap();
    let caller = Caller {
        owner_id,
        machine_id,
        conversation_id: testkit::seed_conversation(&pool, owner_id, machine_id).await,
        execution_id: Uuid::now_v7(),
        call_id: Uuid::now_v7(),
    };
    for provider in ["claude", "codex"] {
        testkit::offer_provider(&pool, machine_id, provider).await;
    }
    let other = testkit::seed(&pool).await;
    testkit::offer_provider(&pool, other.machine_id, "opencode").await;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_observed_at)
         values ('claude','owner',300,now()), ('codex','owner',200,now()),
                ('codex','next',600,now()), ('opencode','owner',700,now())",
    )
    .execute(&pool)
    .await
    .unwrap();

    let fetch = || async {
        if matches!(read, Read::Report) {
            return session_tools::call(
                &context,
                &caller,
                "limits.report",
                json!({"provider": "codex"}),
            )
            .await
            .unwrap();
        }
        let path = match read {
            Read::Full => "/api/v1/limits",
            Read::Pair => "/api/v1/limits?provider=codex&account=owner",
            Read::Snapshot => "/api/v1/snapshot/conversations",
            Read::Report => unreachable!(),
        };
        let response = client.send(Method::GET, path, None, None).await;
        assert_eq!(response.status.as_u16(), 200);
        response.json()
    };
    let readings = |response: &Value| {
        let rows = match read {
            Read::Report => &response["providers"],
            Read::Snapshot => &response["data"]["limits"],
            _ => response,
        };
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let used = if matches!(read, Read::Report) {
                    row["windows"][1]["used_percent"].as_f64().unwrap()
                } else {
                    row["weekly"]["used_pct"].as_f64().unwrap()
                };
                (
                    row["provider"].as_str().unwrap().to_owned(),
                    row["account"].as_str().unwrap().to_owned(),
                    used,
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = |account: &str, codex: f64| {
        let codex = ("codex".to_owned(), account.to_owned(), codex);
        let claude = ("claude".to_owned(), "owner".to_owned(), 30.0);
        match read {
            Read::Report => vec![codex, claude],
            Read::Pair if account == "owner" => vec![codex],
            Read::Pair => vec![],
            _ => vec![claude, codex],
        }
    };
    let before = fetch().await;
    assert_eq!(readings(&before), expected("owner", 20.0));

    let mut writer = pool.begin().await.unwrap();
    // Второй запрос каталога ждёт замок, когда первый уже прочитал прежний харнесс.
    sqlx::query("lock table go_profile_sources in access exclusive mode")
        .execute(&mut *writer)
        .await
        .unwrap();
    let holder = locks::pid(&mut writer).await;
    let change = async {
        locks::waiting_behind(&pool, holder, 1).await;
        sqlx::query(
            "update machine_harnesses set account='next' where machine_id=$1 and provider='codex'",
        )
        .bind(machine_id)
        .execute(&mut *writer)
        .await
        .unwrap();
        sqlx::query(
            "update provider_limits set weekly_used_permille=840
             where provider='codex' and account='owner'",
        )
        .execute(&mut *writer)
        .await
        .unwrap();
        if matches!(read, Read::Snapshot) {
            events::append(
                &mut writer,
                NewEvent {
                    scope: Scope::Conversations { owner_id },
                    kind: "limits_pair_invalidated",
                    conversation_id: None,
                    execution_id: None,
                    payload: json!({"provider": "codex", "account": "owner"}),
                    correlation_id: Uuid::now_v7(),
                },
            )
            .await
            .unwrap();
        }
        writer.commit().await.unwrap();
    };
    let (during, ()) = tokio::join!(fetch(), change);
    let after = fetch().await;
    assert_eq!(readings(&after), expected("next", 60.0));
    if matches!(read, Read::Snapshot) {
        assert_eq!(during["cursor"], before["cursor"]);
        assert_ne!(after["cursor"], before["cursor"]);
    }
    assert_eq!(
        readings(&during),
        expected("owner", 20.0),
        "mixed limits generation"
    );
}

#[tokio::test]
async fn http_full_uses_one_limits_generation() {
    check(testkit::db().await, Read::Full).await;
}

#[tokio::test]
async fn http_pair_uses_one_limits_generation() {
    check(testkit::db().await, Read::Pair).await;
}

#[tokio::test]
async fn mcp_report_uses_one_limits_generation() {
    check(testkit::db().await, Read::Report).await;
}

#[tokio::test]
async fn conversation_snapshot_keeps_limits_at_its_cursor() {
    check(testkit::db().await, Read::Snapshot).await;
}
