//! Статус провайдеров: опрос страницы statuspage на локальном сервере, хранение,
//! событие только при смене уровня, устаревание, поле `status` в API и строка
//! `canterlot_limits`.

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use canterlot_hub::{
    config::{ProviderStatusConfig, StatusPage},
    provider_status::{self, ProviderIncident, ProviderStatusLevel},
    testkit,
};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const CLAUDE: &str = include_str!("../fixtures/provider_status/claude_summary.json");
const OPENCODE: &str = include_str!("../fixtures/provider_status/opencode_status.json");
const INTERVAL: std::time::Duration = std::time::Duration::from_secs(180);

#[derive(Clone, Default)]
struct Fake {
    body: Arc<Mutex<Option<String>>>,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
}

impl Fake {
    fn set(&self, body: Option<&str>) {
        *self.body.lock().unwrap() = body.map(str::to_owned);
    }
}

/// Локальная страница статуса: тело задаёт тест, `None` — ответ 503.
async fn serve(fake: Fake) -> String {
    serve_at(fake, "/api/v2/summary.json").await
}

async fn serve_at(fake: Fake, path: &'static str) -> String {
    let app = Router::new().route(
        path,
        get(move |headers: HeaderMap| {
            let fake = fake.clone();
            async move {
                fake.headers.lock().unwrap().push(headers);
                match fake.body.lock().unwrap().clone() {
                    Some(body) => (StatusCode::OK, body),
                    None => (StatusCode::SERVICE_UNAVAILABLE, String::new()),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}{path}")
}

fn claude_page(url: &str) -> StatusPage {
    let mut page = ProviderStatusConfig::default()
        .pages()
        .into_iter()
        .find(|page| page.provider == "claude")
        .unwrap();
    page.url = url.to_owned();
    page
}

fn operational() -> String {
    json!({
        "page": {"url": "https://status.claude.com"},
        "status": {"indicator": "none", "description": "All Systems Operational"},
        "components": [
            {"name": "Claude Code", "status": "operational"},
            {"name": "Claude API (api.anthropic.com)", "status": "operational"}
        ],
        "incidents": []
    })
    .to_string()
}

async fn changes(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "select payload from events where kind='provider_status_changed' order by committed_at,id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

type EventRow = (
    Uuid,
    String,
    i64,
    String,
    Value,
    Uuid,
    chrono::DateTime<Utc>,
);

async fn event_rows(pool: &PgPool) -> Vec<Value> {
    let rows: Vec<EventRow> = sqlx::query_as(
        "select id,scope,scope_seq,kind,payload,correlation_id,committed_at from events
              where kind='provider_status_changed' order by committed_at,id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(id, scope, seq, kind, payload, correlation, at)| {
            let at = at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            json!({
                "v": 1, "id": id, "scope": scope.rsplit_once(':').map_or(scope.clone(), |(_, s)| s.to_owned()),
                "scope_seq": seq.to_string(), "scope_seq_from": seq.to_string(),
                "committed_at": at, "committed_at_from": at,
                "conversation_id": null, "execution_id": null,
                "correlation_id": correlation, "kind": kind, "payload": payload,
            })
        })
        .collect()
}

fn validator() -> jsonschema::Validator {
    let mut schema: Value =
        serde_json::from_str(include_str!("../../../../docs/api/events.schema.json")).unwrap();
    schema["$ref"] = json!("#/$defs/provider_status_changed");
    schema.as_object_mut().unwrap().remove("oneOf");
    jsonschema::validator_for(&schema).unwrap()
}

#[tokio::test]
async fn poller_stores_the_level_and_announces_only_changes() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let fake = Fake::default();
    fake.set(Some(CLAUDE));
    let url = serve(fake.clone()).await;
    let page = claude_page(&url);
    let client = provider_status::client().unwrap();
    let mut conn = pool.acquire().await.unwrap();

    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let status = provider_status::load(&mut conn, "claude", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.level, ProviderStatusLevel::PartialOutage);
    assert_eq!(status.url, "https://status.claude.com");
    assert_eq!(status.incidents[0].name, "Elevated errors on Claude Code");
    assert!(!status.stale);
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0]["provider"], "claude");
    assert_eq!(seen[0]["status"]["level"], "partial_outage");
    assert_eq!(
        seen[0]["status"]["components"],
        json!(["Claude API (api.anthropic.com)", "Claude Code"])
    );
    let owner_scope: String =
        sqlx::query_scalar("select scope from events where kind='provider_status_changed' limit 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        owner_scope,
        format!("owner:{}:conversations", seed.owner_id)
    );

    // Тот же уровень — без события.
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    assert_eq!(changes(&pool).await.len(), 1);

    fake.set(Some(&operational()));
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1]["status"]["level"], "ok");
    assert_eq!(seen[1]["status"]["incidents"], json!([]));

    // Один сбой опроса не меняет уровень: данные ещё свежие.
    fake.set(None);
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    assert_eq!(changes(&pool).await.len(), 2);
    let failed: bool =
        sqlx::query_scalar("select failed from provider_status where provider='claude'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(failed);

    // Данные старше трёх периодов: `unknown`, подробности остаются и помечены устаревшими.
    sqlx::query("update provider_status set expires_at=$1 where provider='claude'")
        .bind(Utc::now() - TimeDelta::seconds(1))
        .execute(&pool)
        .await
        .unwrap();
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2]["status"]["level"], "unknown");
    assert_eq!(seen[2]["status"]["stale"], true);
    assert_eq!(seen[2]["status"]["description"], "All Systems Operational");
    assert!(seen[2]["status"]["fetched_at"].is_string());

    let validator = validator();
    for event in event_rows(&pool).await {
        assert!(
            validator.is_valid(&event),
            "{event}: {:?}",
            validator
                .iter_errors(&event)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        );
    }

    let headers = fake.headers.lock().unwrap();
    assert_eq!(headers.len(), 5);
    for request in headers.iter() {
        assert_eq!(request["user-agent"], "canterlot-hub");
        assert!(request.get("cookie").is_none());
        assert!(request.get("authorization").is_none());
    }
}

/// Лента OpenCode идёт тем же путём, что и statuspage: хранение, событие, устаревший ответ.
#[tokio::test]
async fn poller_reads_the_opencode_feed_and_distrusts_a_stale_one() {
    let pool = canterlot_hub::testkit::db().await;
    testkit::seed(&pool).await;
    let fake = Fake::default();
    fake.set(Some(OPENCODE));
    let url = serve_at(fake.clone(), "/status/api/status").await;
    let mut page = ProviderStatusConfig::default()
        .pages()
        .into_iter()
        .find(|page| page.provider == "opencode")
        .unwrap();
    page.url = url.clone();
    let client = provider_status::client().unwrap();
    let mut conn = pool.acquire().await.unwrap();

    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let status = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.level, ProviderStatusLevel::Degraded);
    assert_eq!(status.components, ["Go"]);
    assert_eq!(status.url, url.trim_end_matches("/api/status"));
    assert_eq!(status.incidents[0].name, "Elevated error rates on Go");
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0]["provider"], "opencode");
    assert_eq!(seen[0]["status"]["level"], "degraded");
    let validator = validator();
    for event in event_rows(&pool).await {
        assert!(validator.is_valid(&event), "{event}");
    }

    // `stale: true` — чтению нельзя верить: как неудачный опрос, прежние данные остаются.
    let mut feed: Value = serde_json::from_str(OPENCODE).unwrap();
    feed["stale"] = json!(true);
    feed["components"] = json!([{"service": "go", "status": "outage", "reason": "errors"}]);
    fake.set(Some(&feed.to_string()));
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    assert_eq!(changes(&pool).await.len(), 1);
    let (level, failed): (String, bool) =
        sqlx::query_as("select level,failed from provider_status where provider='opencode'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(level, "degraded");
    assert!(failed);

    let headers = fake.headers.lock().unwrap();
    assert_eq!(headers.len(), 2);
    for request in headers.iter() {
        assert_eq!(request["user-agent"], "canterlot-hub");
        assert!(request.get("cookie").is_none());
        assert!(request.get("authorization").is_none());
    }
}

fn opencode_console_feed(console_outage: bool) -> String {
    let (status, console, reason, incidents) = if console_outage {
        (
            "outage",
            "outage",
            "errors",
            json!([{
                "id": "console-1",
                "service": "console",
                "startedAt": 1_795_919_972_498i64,
                "status": "outage",
                "reason": "errors"
            }]),
        )
    } else {
        ("degraded", "operational", "none", json!([]))
    };
    json!({
        "stale": false,
        "status": status,
        "components": [
            {"service": "console", "status": console, "reason": reason},
            {"service": "go", "status": "operational", "reason": "none"},
            {"service": "inference", "status": "operational", "reason": "none"}
        ],
        "incidents": incidents
    })
    .to_string()
}

async fn opencode_page() -> (Fake, StatusPage) {
    let fake = Fake::default();
    fake.set(Some(&opencode_console_feed(true)));
    let url = serve_at(fake.clone(), "/status/api/status").await;
    let mut page = ProviderStatusConfig::default()
        .pages()
        .into_iter()
        .find(|page| page.provider == "opencode")
        .unwrap();
    page.url = url;
    (fake, page)
}

/// Сбой Console API приходит вместе с обычным статусом, но своим полем и своим
/// событием: поколение Go и Inference остаётся `ok`, а восстановление Console API
/// тоже объявляется.
#[tokio::test]
async fn console_only_incident_changes_are_announced_without_touching_generation() {
    let pool = canterlot_hub::testkit::db().await;
    testkit::seed(&pool).await;
    let (fake, page) = opencode_page().await;
    let client = provider_status::client().unwrap();
    let mut conn = pool.acquire().await.unwrap();

    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let status = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.level, ProviderStatusLevel::Ok);
    assert!(status.components.is_empty());
    assert!(status.incidents.is_empty());
    let console = status.console.expect("Console API is stored separately");
    assert_eq!(console.level, ProviderStatusLevel::MajorOutage);
    assert_eq!(console.description, "Elevated error rates");
    assert_eq!(
        console.incidents,
        [ProviderIncident {
            name: "Elevated error rates on Console API".into(),
            url: None,
        }]
    );
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0]["status"]["level"], "ok");
    assert_eq!(seen[0]["status"]["components"], json!([]));
    assert_eq!(seen[0]["status"]["incidents"], json!([]));
    assert_eq!(seen[0]["status"]["console"]["level"], "major_outage");
    assert_eq!(
        seen[0]["status"]["console"]["incidents"][0]["name"],
        "Elevated error rates on Console API"
    );
    let validator = validator();
    for event in event_rows(&pool).await {
        assert!(validator.is_valid(&event), "{event}");
    }

    // Тот же ответ — без повторного события.
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    assert_eq!(changes(&pool).await.len(), 1);

    // Неудачный опрос держит предупреждение до истечения срока.
    fake.set(None);
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let held = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    let failed: bool =
        sqlx::query_scalar("select failed from provider_status where provider='opencode'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(failed);
    assert_eq!(held.level, ProviderStatusLevel::Ok);
    assert_eq!(
        held.console.as_ref().unwrap().level,
        ProviderStatusLevel::MajorOutage
    );
    assert_eq!(changes(&pool).await.len(), 1);

    // Восстановление только Console API при том же `ok` поколения.
    fake.set(Some(&opencode_console_feed(false)));
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let recovered = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.level, ProviderStatusLevel::Ok);
    let console = recovered.console.unwrap();
    assert_eq!(console.level, ProviderStatusLevel::Ok);
    assert!(console.incidents.is_empty());
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1]["status"]["level"], "ok");
    assert_eq!(seen[1]["status"]["console"]["level"], "ok");
}

/// Явно перечисленный `console` в `[provider_status.opencode].components` не попадает
/// в уровень поколения, но обычный сбой Go по-прежнему его меняет.
#[tokio::test]
async fn explicit_console_component_stays_out_of_generation_status() {
    let pool = canterlot_hub::testkit::db().await;
    testkit::seed(&pool).await;
    let (fake, mut page) = opencode_page().await;
    page.components = vec!["go".into(), "inference".into(), "console".into()];
    let client = provider_status::client().unwrap();
    let mut conn = pool.acquire().await.unwrap();

    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let status = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.level, ProviderStatusLevel::Ok);
    assert!(status.components.is_empty());
    assert!(status.incidents.is_empty());
    assert_eq!(
        status.console.expect("console status").level,
        ProviderStatusLevel::MajorOutage
    );

    let feed = json!({
        "stale": false,
        "status": "outage",
        "components": [
            {"service": "console", "status": "outage", "reason": "errors"},
            {"service": "go", "status": "outage", "reason": "latency"},
            {"service": "inference", "status": "operational", "reason": "none"}
        ],
        "incidents": [
            {"id": "console-1", "service": "console", "startedAt": 1,
             "status": "outage", "reason": "errors"},
            {"id": "go-1", "service": "go", "startedAt": 1,
             "status": "outage", "reason": "latency"}
        ]
    });
    fake.set(Some(&feed.to_string()));
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let status = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.level, ProviderStatusLevel::MajorOutage);
    assert_eq!(status.components, ["Go"]);
    assert_eq!(
        status.incidents,
        [ProviderIncident {
            name: "Slow responses on Go".into(),
            url: None,
        }]
    );
    assert_eq!(
        status.console.expect("console status").level,
        ProviderStatusLevel::MajorOutage
    );
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1]["status"]["level"], "major_outage");
    assert_eq!(seen[1]["status"]["components"], json!(["Go"]));
    assert_eq!(seen[1]["status"]["console"]["level"], "major_outage");
}

/// Устаревание и отключение опроса снимают предупреждение Console API, даже когда
/// уровень поколения был и остаётся `unknown`/`ok`.
#[tokio::test]
async fn console_warning_expires_and_is_retired_when_the_feed_is_disabled() {
    let pool = canterlot_hub::testkit::db().await;
    testkit::seed(&pool).await;
    let (fake, page) = opencode_page().await;
    let client = provider_status::client().unwrap();
    let mut conn = pool.acquire().await.unwrap();

    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    assert_eq!(changes(&pool).await.len(), 1);

    // `stale: true` считается сорвавшимся опросом и не стирает прежнее чтение.
    let mut stale: Value = serde_json::from_str(&opencode_console_feed(true)).unwrap();
    stale["stale"] = json!(true);
    fake.set(Some(&stale.to_string()));
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let status = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status.console.as_ref().unwrap().level,
        ProviderStatusLevel::MajorOutage
    );
    assert_eq!(changes(&pool).await.len(), 1);

    // Истечение данных: у поколения unknown, у Console API тоже unknown без инцидентов.
    sqlx::query(
        "update provider_status set expires_at=now()-interval '1 second' where provider='opencode'",
    )
    .execute(&pool)
    .await
    .unwrap();
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    let status = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.level, ProviderStatusLevel::Unknown);
    assert!(status.stale);
    let console = status
        .console
        .expect("expired console remains known as unknown");
    assert_eq!(console.level, ProviderStatusLevel::Unknown);
    assert!(console.incidents.is_empty());
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1]["status"]["console"]["level"], "unknown");
    assert_eq!(seen[1]["status"]["console"]["incidents"], json!([]));

    // Новый сбой, затем `retire` при выключенном опросе: предупреждение снимается.
    fake.set(Some(&opencode_console_feed(true)));
    provider_status::poll_once(&pool, &client, std::slice::from_ref(&page), INTERVAL)
        .await
        .unwrap();
    assert_eq!(changes(&pool).await.len(), 3);
    assert_eq!(provider_status::retire(&pool, Utc::now()).await.unwrap(), 1);
    let status = provider_status::load(&mut conn, "opencode", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.level, ProviderStatusLevel::Unknown);
    assert!(status.console.is_none());
    let seen = changes(&pool).await;
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(seen[3]["status"]["level"], "unknown");
    assert!(seen[3]["status"].get("console").is_none() || seen[3]["status"]["console"].is_null());
}
