//! Название тарифа подписки: приём из отчёта машины, хранение и показ.

use std::sync::Arc;

use canterlot_hub::{
    config::SessionToolsConfig,
    grpc::Ingest as _,
    ingest::Ingest,
    session_tools::{self, Caller, ToolContext, settle::SettleConfig},
    snapshot, testkit,
};
use canterlot_proto::worker::v1::{
    HarnessInfo, LimitObservation, LimitWindow, LimitsReport, MachineReport, ProviderPlan,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{cases::run_cases, task7 as support};

fn plan(provider: &str, account: &str, name: &str, at: DateTime<Utc>) -> ProviderPlan {
    ProviderPlan {
        provider: provider.into(),
        account: account.into(),
        plan: name.into(),
        observed_machine_ms: at.timestamp_millis() as u64,
    }
}

fn weekly(provider: &str, used_permille: u32) -> LimitObservation {
    LimitObservation {
        provider: provider.into(),
        window: LimitWindow::Weekly as i32,
        used_permille,
        resets_at_ms: (Utc::now() + TimeDelta::days(3)).timestamp_millis() as u64,
        observed_machine_ms: Utc::now().timestamp_millis() as u64,
        ..Default::default()
    }
}

async fn report(ingest: &Ingest, machine: Uuid, report: LimitsReport) {
    ingest.limits_report(machine, report).await.unwrap();
}

async fn report_plans(pool: &PgPool, machine: Uuid, plans: Vec<ProviderPlan>) {
    report(
        &Ingest::new(pool.clone()),
        machine,
        LimitsReport {
            plans,
            ..Default::default()
        },
    )
    .await;
}

/// Сохранённые тарифы одной учётной записи. Таблица общая на всех владельцев, поэтому каждый
/// случай берёт свою метку.
async fn stored(pool: &PgPool, account: &str) -> Vec<(String, String)> {
    sqlx::query_as("select provider,plan from provider_plans where account=$1 order by provider")
        .bind(account)
        .fetch_all(pool)
        .await
        .unwrap()
}

fn rows(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(provider, name)| ((*provider).to_owned(), (*name).to_owned()))
        .collect()
}

async fn a_plan_is_taken_only_from_a_machine_that_offers_the_provider(pool: PgPool) {
    let seed = testkit::seed(&pool).await;
    testkit::offer_provider(&pool, seed.machine_id, "claude").await;
    let now = Utc::now();
    report_plans(
        &pool,
        seed.machine_id,
        vec![
            plan("claude", "a-offer", "Claude Max", now),
            plan("codex", "a-offer", "plus", now),
            plan("kimi", "a-offer", "Moderato", now),
            plan("nobody", "a-offer", "Pro", now),
        ],
    )
    .await;
    assert_eq!(
        stored(&pool, "a-offer").await,
        rows(&[("claude", "Claude Max")])
    );
}

async fn an_invalid_plan_name_is_dropped_and_a_valid_one_is_trimmed(pool: PgPool) {
    let seed = testkit::seed(&pool).await;
    testkit::offer_provider(&pool, seed.machine_id, "claude").await;
    let now = Utc::now();
    let longest = "x".repeat(48);
    for (account, name, expected) in [
        ("v-empty", "", None),
        ("v-blank", "   ", None),
        ("v-long", &*"x".repeat(49), None),
        ("v-mail", "owner@example.com", None),
        ("v-slash", "Max/Org", None),
        ("v-newline", "Claude\nMax", None),
        ("v-longest", &*longest, Some(longest.as_str())),
        (
            "v-trim",
            "  Max (20x) +1.5_a-b  ",
            Some("Max (20x) +1.5_a-b"),
        ),
    ] {
        report_plans(
            &pool,
            seed.machine_id,
            vec![plan("claude", account, name, now)],
        )
        .await;
        let expected: Vec<(String, String)> = expected
            .map(|name| rows(&[("claude", name)]))
            .unwrap_or_default();
        assert_eq!(stored(&pool, account).await, expected, "{account}");
    }
    // Негодная метка учётной записи отбрасывает факт и не роняет отчёт.
    report_plans(
        &pool,
        seed.machine_id,
        vec![plan("claude", "Not Valid", "Claude Max", now)],
    )
    .await;
    assert!(stored(&pool, "Not Valid").await.is_empty());
}

async fn an_older_observation_does_not_overwrite_a_newer_plan(pool: PgPool) {
    let seed = testkit::seed(&pool).await;
    testkit::offer_provider(&pool, seed.machine_id, "claude").await;
    let now = Utc::now();
    for (name, age, expected) in [
        ("Claude Max 5x", 10, "Claude Max 5x"),
        ("Claude Max 20x", 5, "Claude Max 20x"),
        ("Claude Pro", 30, "Claude Max 20x"),
        ("Claude Max", 1, "Claude Max"),
    ] {
        report_plans(
            &pool,
            seed.machine_id,
            vec![plan(
                "claude",
                "o-order",
                name,
                now - TimeDelta::minutes(age),
            )],
        )
        .await;
        assert_eq!(
            stored(&pool, "o-order").await,
            rows(&[("claude", expected)]),
            "{name}"
        );
    }
}

/// Пустая метка разбирается так же, как у показаний: `owner`, пока машина не объявила другую.
async fn an_unstamped_plan_follows_the_observation_account_rule(pool: PgPool) {
    let foreign = testkit::seed(&pool).await;
    let report_catalog = MachineReport {
        harnesses: vec![HarnessInfo {
            harness: "codex".into(),
            provider: "codex".into(),
            title: "codex".into(),
            account: "u-foreign".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_report(
        &pool,
        foreign.owner_id,
        foreign.machine_id,
        &report_catalog,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    report_plans(
        &pool,
        foreign.machine_id,
        vec![plan("codex", "", "pro", Utc::now())],
    )
    .await;
    assert!(stored(&pool, "owner").await.is_empty());
    assert!(stored(&pool, "u-foreign").await.is_empty());

    let own = testkit::seed(&pool).await;
    testkit::offer_provider(&pool, own.machine_id, "codex").await;
    report_plans(
        &pool,
        own.machine_id,
        vec![plan("codex", "", "plus", Utc::now())],
    )
    .await;
    assert_eq!(stored(&pool, "owner").await, rows(&[("codex", "plus")]));
}

#[tokio::test]
async fn plan_ingest_cases() {
    let pool = testkit::db().await;
    run_cases!(
        pool.clone();
        a_plan_is_taken_only_from_a_machine_that_offers_the_provider,
        an_invalid_plan_name_is_dropped_and_a_valid_one_is_trimmed,
        an_older_observation_does_not_overwrite_a_newer_plan,
        an_unstamped_plan_follows_the_observation_account_rule,
    );
}

fn context(pool: &PgPool) -> ToolContext {
    ToolContext {
        memory: Default::default(),
        pool: pool.clone(),
        config: Arc::new(SessionToolsConfig::default()),
        limits: Default::default(),
        settle: SettleConfig {
            idle_quiet: std::time::Duration::from_secs(5),
            idle_background_max: std::time::Duration::from_secs(15 * 60),
            nudge_enabled: true,
        },
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: std::time::Duration::from_secs(1800),
        routing_queue_horizon: std::time::Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: canterlot_hub::session::Registry::new(Default::default()),
        shutdown: tokio_util::sync::CancellationToken::new(),
    }
}

/// `plan` каждой строки по провайдеру.
fn plans_of(list: &Value) -> Vec<(String, Value)> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["provider"].as_str().unwrap().to_owned(),
                row["plan"].clone(),
            )
        })
        .collect()
}

/// `plan` из событий `limits_changed` провайдера по порядку.
async fn event_plans(pool: &PgPool, provider: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "select payload->'plan' from events
          where kind='limits_changed' and payload->>'provider'=$1 order by scope_seq",
    )
    .bind(provider)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_plan_label_reaches_the_limits_view_events_snapshot_and_report() {
    let pool = testkit::db().await;
    let f = support::Fixture::new(pool.clone()).await;
    let machine = f.seed.machine_id;
    testkit::offer_provider(&pool, machine, "codex").await;
    testkit::offer_provider(&pool, machine, "opencode").await;
    // Без сверенных часов показания не считаются свежими и событий не порождают.
    let registry = canterlot_hub::session::Registry::new(Default::default());
    let _session = testkit::fake_session(&registry, machine, &[], false);
    let ingest = Ingest::new(pool.clone()).with_registry(registry);
    let earlier = Utc::now() - TimeDelta::minutes(5);
    report(
        &ingest,
        machine,
        LimitsReport {
            observations: vec![
                weekly("claude", 100),
                weekly("codex", 200),
                weekly("opencode", 300),
            ],
            plans: vec![
                plan("claude", "", "Claude Max 20x", earlier),
                plan("codex", "", "plus", earlier),
            ],
            ..Default::default()
        },
    )
    .await;

    let expected = vec![
        ("claude".to_owned(), json!("Claude Max 20x")),
        ("codex".to_owned(), json!("ChatGPT Plus")),
        ("opencode".to_owned(), Value::Null),
    ];
    let limits = f.get("/api/v1/limits").await;
    assert_eq!(plans_of(&limits), expected);
    let list = snapshot::conversations(&pool, f.seed.owner_id)
        .await
        .unwrap();
    assert_eq!(
        plans_of(&serde_json::to_value(&list.data.limits).unwrap()),
        expected
    );
    assert_eq!(event_plans(&pool, "codex").await, [json!("ChatGPT Plus")]);
    assert_eq!(event_plans(&pool, "opencode").await, [Value::Null]);

    let caller = Caller {
        owner_id: f.seed.owner_id,
        conversation_id: f.seed.conversation_id,
        execution_id: Uuid::now_v7(),
        machine_id: machine,
        call_id: Uuid::now_v7(),
    };
    let tool = session_tools::call(&context(&pool), &caller, "limits.report", json!({}))
        .await
        .unwrap();
    let text = tool["text"].as_str().unwrap();
    assert!(
        text.contains("Claude API budget, plan Claude Max 20x: weekly window"),
        "{text}"
    );
    assert!(
        text.contains("Codex API budget, plan ChatGPT Plus: weekly window"),
        "{text}"
    );
    assert!(
        text.contains("OpenCode API budget: weekly window"),
        "{text}"
    );

    // Тот же тариф следующим опросом ленту не пополняет.
    report_plans(
        &pool,
        machine,
        vec![plan(
            "codex",
            "",
            "plus",
            Utc::now() - TimeDelta::minutes(2),
        )],
    )
    .await;
    assert_eq!(event_plans(&pool, "codex").await.len(), 1);
    // Новый тариф доходит до клиентов и без нового показания.
    report_plans(&pool, machine, vec![plan("codex", "", "pro", Utc::now())]).await;
    assert_eq!(
        event_plans(&pool, "codex").await,
        [json!("ChatGPT Plus"), json!("ChatGPT Pro")]
    );
}
