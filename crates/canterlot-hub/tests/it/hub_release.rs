//! Новый выпуск canterlot: хаб сам спрашивает GitHub, хранит последний и отдаёт PWA.
//!
//! Локальный сервер играет роль `api.github.com`: тесты задают ответы заранее и смотрят,
//! что хаб запросил и что запомнил.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::get,
};
use canterlot_hub::{
    config::{DeploymentKind, UpdatesConfig},
    http::{self, AppState},
    testkit::{self, TestClient},
    updates::{Checker, ManualError, Outcome},
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

const PATH: &str = "/repos/Fenicu/canterlot/releases/latest";

struct Reply {
    status: StatusCode,
    etag: Option<&'static str>,
    retry_after: Option<u64>,
    body: String,
}

impl Reply {
    /// Выпуск с перечисленными файлами в `assets`.
    fn release(tag: &str, assets: &[&str]) -> Self {
        let body = json!({
            "tag_name": tag,
            "published_at": "2026-12-04T09:30:00Z",
            "body": "### Добавлено\n\n- Новая кнопка",
            "assets": assets
                .iter()
                .map(|name| json!({ "name": name }))
                .collect::<Vec<_>>(),
        })
        .to_string();
        Self {
            status: StatusCode::OK,
            etag: Some("\"v1\""),
            retry_after: None,
            body,
        }
    }

    fn raw(tag: &str, notes: &str) -> Self {
        let body = json!({
            "tag_name": tag,
            "published_at": "2026-12-04T09:30:00Z",
            "body": notes,
            "assets": [{"name": "SHA256SUMS"}, {"name": "compose.yaml"}],
        })
        .to_string();
        Self {
            status: StatusCode::OK,
            etag: Some("\"v1\""),
            retry_after: None,
            body,
        }
    }

    fn not_modified() -> Self {
        Self {
            status: StatusCode::NOT_MODIFIED,
            etag: Some("\"v1\""),
            retry_after: None,
            body: String::new(),
        }
    }

    fn status(code: u16) -> Self {
        Self {
            status: StatusCode::from_u16(code).unwrap(),
            etag: None,
            retry_after: None,
            body: String::new(),
        }
    }

    fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }
}

#[derive(Default)]
struct State {
    replies: VecDeque<Reply>,
    requests: Vec<HeaderMap>,
}

/// Локальный `api.github.com`: ответы выдаются по одному, запросы запоминаются.
#[derive(Clone, Default)]
struct Fake {
    state: Arc<Mutex<State>>,
}

impl Fake {
    fn hits(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    fn header(&self, index: usize, name: &str) -> Option<String> {
        self.state.lock().unwrap().requests[index]
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }
}

async fn serve(replies: Vec<Reply>) -> (Fake, String) {
    let fake = Fake::default();
    *fake.state.lock().unwrap() = State {
        replies: replies.into(),
        requests: Vec::new(),
    };
    let handler = {
        let fake = fake.clone();
        move |headers: HeaderMap| {
            let fake = fake.clone();
            async move {
                let reply = {
                    let mut state = fake.state.lock().unwrap();
                    state.requests.push(headers);
                    state
                        .replies
                        .pop_front()
                        .unwrap_or_else(|| Reply::status(500))
                };
                let mut response = Response::builder()
                    .status(reply.status)
                    .header("content-type", "application/json");
                if let Some(etag) = reply.etag {
                    response = response.header("etag", etag);
                }
                if let Some(seconds) = reply.retry_after {
                    response = response.header("retry-after", seconds.to_string());
                }
                response.body(axum::body::Body::from(reply.body)).unwrap()
            }
        }
    };
    let app = Router::new().route(PATH, get(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (fake, format!("http://{addr}"))
}

fn checker(pool: &PgPool, base: &str, check: bool, kind: DeploymentKind) -> Arc<Checker> {
    Arc::new(
        Checker::new(pool.clone(), &UpdatesConfig { check }, kind).with_api_base(base.to_owned()),
    )
}

#[derive(sqlx::FromRow)]
struct Stored {
    version: Option<String>,
    tag: Option<String>,
    published_at: Option<DateTime<Utc>>,
    notes: Option<String>,
    checked_at: DateTime<Utc>,
    etag: Option<String>,
    last_error: Option<String>,
}

async fn stored(pool: &PgPool) -> Option<Stored> {
    sqlx::query_as(
        "select version, tag, published_at, notes, checked_at, etag, last_error
           from release_check where id = 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Пишет отметку проверки, как её оставил бы прошлый запуск хаба.
async fn set_checked_at(pool: &PgPool, at: DateTime<Utc>) {
    sqlx::query(
        "insert into release_check(id, checked_at) values (1, $1)
         on conflict (id) do update set checked_at = excluded.checked_at",
    )
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-07T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

#[tokio::test]
async fn release_without_assets_is_ignored() {
    let (fake, base) = serve(vec![
        Reply::release("v1.2.0", &["SHA256SUMS", "compose.yaml"]),
        Reply::release("v1.3.0", &["compose.yaml"]),
    ])
    .await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, true, DeploymentKind::Compose);

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Updated);
    let first = stored(&pool).await.unwrap();
    assert_eq!(first.version.as_deref(), Some("1.2.0"));
    assert_eq!(first.tag.as_deref(), Some("v1.2.0"));
    assert_eq!(
        first
            .published_at
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "2026-12-04T09:30:00.000Z"
    );

    // Выпуск без SHA256SUMS ещё не готов к обновлению: прежнее значение остаётся.
    let later = now() + TimeDelta::minutes(5);
    assert_eq!(checker.check(later).await.unwrap(), Outcome::Ignored);
    let second = stored(&pool).await.unwrap();
    assert_eq!(second.version.as_deref(), Some("1.2.0"));
    assert_eq!(second.notes, first.notes);
    assert_eq!(second.last_error, None);
    assert_eq!(second.checked_at, later);
    assert_eq!(fake.hits(), 2);
}

#[tokio::test]
async fn non_canonical_tag_is_ignored() {
    let (fake, base) = serve(
        ["1.2.3", "v01.2.3", "v1.2.3.4", "v1234567.1.1", "v1.2.x"]
            .into_iter()
            .map(|tag| Reply::release(tag, &["SHA256SUMS", "compose.yaml"]))
            .collect(),
    )
    .await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, true, DeploymentKind::Compose);

    for _ in 0..5 {
        assert_eq!(checker.check(now()).await.unwrap(), Outcome::Ignored);
    }
    let row = stored(&pool).await.unwrap();
    assert_eq!(row.version, None);
    assert_eq!(row.last_error, None);
    assert_eq!(fake.hits(), 5);
}

#[tokio::test]
async fn etag_304_keeps_value() {
    let (fake, base) = serve(vec![
        Reply::release("v1.4.0", &["SHA256SUMS", "compose.yaml"]),
        Reply::not_modified(),
    ])
    .await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, true, DeploymentKind::Compose);

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Updated);
    let first = stored(&pool).await.unwrap();
    let later = now() + TimeDelta::hours(6);
    assert_eq!(checker.check(later).await.unwrap(), Outcome::NotModified);
    let second = stored(&pool).await.unwrap();
    assert_eq!(second.version.as_deref(), Some("1.4.0"));
    assert_eq!(second.notes, first.notes);
    assert_eq!(second.etag.as_deref(), Some("\"v1\""));
    assert_eq!(second.checked_at, later);
    assert_eq!(second.last_error, None);
    // Условный запрос: второй запрос несёт ETag прошлого ответа.
    assert_eq!(fake.header(0, "if-none-match"), None);
    assert_eq!(fake.header(1, "if-none-match").as_deref(), Some("\"v1\""));
    assert_eq!(
        fake.header(0, "user-agent").as_deref(),
        Some("canterlot-hub")
    );
}

#[tokio::test]
async fn rate_limited_keeps_last_good_and_records_error() {
    let (fake, base) = serve(vec![
        Reply::release("v1.5.0", &["SHA256SUMS", "compose.yaml"]),
        Reply::status(429),
    ])
    .await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, true, DeploymentKind::Compose);

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Updated);
    let first = stored(&pool).await.unwrap();
    let later = now() + TimeDelta::hours(6);
    assert_eq!(checker.check(later).await.unwrap(), Outcome::Failed);
    let second = stored(&pool).await.unwrap();
    assert_eq!(second.version.as_deref(), Some("1.5.0"));
    assert_eq!(second.notes, first.notes);
    assert_eq!(second.last_error.as_deref(), Some("http_429"));
    assert_eq!(second.checked_at, later);
    assert_eq!(fake.hits(), 2);
}

#[tokio::test]
async fn retry_after_is_honoured() {
    let (fake, base) = serve(vec![
        Reply::status(429).retry_after(120),
        Reply::release("v1.6.0", &["SHA256SUMS", "compose.yaml"]),
    ])
    .await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, true, DeploymentKind::Compose);

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Failed);
    // Ручная проверка до срока из Retry-After не ходит в сеть.
    assert!(matches!(
        checker.manual(now() + TimeDelta::seconds(60)).await,
        Err(ManualError::TooSoon)
    ));
    assert_eq!(fake.hits(), 1);
    // После срока — ходит и запоминает выпуск.
    checker
        .manual(now() + TimeDelta::seconds(121))
        .await
        .unwrap();
    assert_eq!(fake.hits(), 2);
    assert_eq!(
        stored(&pool).await.unwrap().version.as_deref(),
        Some("1.6.0")
    );
}

#[tokio::test]
async fn notes_trailer_removed_and_capped() {
    let long = "абвгдеёж".repeat(5000);
    let (fake, base) = serve(vec![
        Reply::raw(
            "v1.7.0",
            "### Добавлено\n\n- Кнопка\n\n### Файлы\n\nСписок файлов выпуска",
        ),
        Reply::raw("v1.8.0", &long),
    ])
    .await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, true, DeploymentKind::Compose);

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Updated);
    assert_eq!(
        stored(&pool).await.unwrap().notes.as_deref(),
        Some("### Добавлено\n\n- Кнопка")
    );

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Updated);
    let notes = stored(&pool).await.unwrap().notes.unwrap();
    assert!(notes.len() <= 32 * 1024, "notes stay within the cap");
    assert!(notes.len() >= 32 * 1024 - 3, "the cap is used fully");
    assert!(notes.chars().all(|c| c == 'а' || "бвгдеёж".contains(c)));
    assert_eq!(fake.hits(), 2);
}

#[tokio::test]
async fn check_off_makes_no_request() {
    let (fake, base) = serve(vec![]).await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, false, DeploymentKind::Compose);

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Skipped);
    assert_eq!(checker.startup(now()).await.unwrap(), None);
    assert_eq!(fake.hits(), 0);
    let view = checker.view().await.unwrap();
    assert_eq!(view.check, "off");
}

#[tokio::test]
async fn non_compose_deployment_never_checks() {
    let (fake, base) = serve(vec![]).await;
    let pool = testkit::db().await;
    for kind in [DeploymentKind::Manual, DeploymentKind::Installer] {
        let checker = checker(&pool, &base, true, kind);
        assert_eq!(checker.check(now()).await.unwrap(), Outcome::Skipped);
        assert_eq!(checker.startup(now()).await.unwrap(), None);
    }
    assert_eq!(fake.hits(), 0);
}

#[tokio::test]
async fn start_checks_only_when_stale() {
    let (fake, base) = serve(vec![Reply::release(
        "v1.9.0",
        &["SHA256SUMS", "compose.yaml"],
    )])
    .await;
    let pool = testkit::db().await;
    let checker = checker(&pool, &base, true, DeploymentKind::Compose);

    set_checked_at(&pool, now() - TimeDelta::hours(1)).await;
    assert_eq!(checker.startup(now()).await.unwrap(), None);
    assert_eq!(fake.hits(), 0);

    set_checked_at(&pool, now() - TimeDelta::hours(7)).await;
    assert_eq!(
        checker.startup(now()).await.unwrap(),
        Some(Outcome::Updated)
    );
    assert_eq!(fake.hits(), 1);
}

#[tokio::test]
async fn check_endpoint_owner_only_and_rate_limited() {
    let (fake, base) = serve(vec![Reply::release(
        "v2.0.0",
        &["SHA256SUMS", "compose.yaml"],
    )])
    .await;
    let pool = testkit::db().await;
    let (mut deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let release_check = checker(&pool, &base, true, DeploymentKind::Compose);
    deps.release_check = release_check;
    let router = http::router(AppState::new(deps));

    let anonymous = TestClient::in_process(router.clone());
    let denied = anonymous
        .send(axum::http::Method::GET, "/api/v1/hub-release", None, None)
        .await;
    assert_eq!(denied.status, 401);

    let owner = TestClient::in_process(router).as_owner();
    let empty: Value = owner
        .send(axum::http::Method::GET, "/api/v1/hub-release", None, None)
        .await
        .json();
    assert_eq!(
        empty,
        json!({
            "current": env!("CARGO_PKG_VERSION"),
            "check": "on",
            "latest": null,
            "checked_at": null,
            "check_error": null,
            "updater": {"available": false, "reason": "not_enabled", "run": null}
        })
    );

    let checked = owner
        .send(
            axum::http::Method::POST,
            "/api/v1/hub-release/check",
            None,
            None,
        )
        .await;
    assert_eq!(checked.status, 200);
    let view: Value = checked.json();
    assert_eq!(view["latest"]["version"], "2.0.0");
    assert_eq!(view["latest"]["published_at"], "2026-12-04T09:30:00.000Z");
    assert_eq!(
        view["latest"]["notes_markdown"],
        "### Добавлено\n\n- Новая кнопка"
    );
    assert!(view["checked_at"].is_string());
    assert_eq!(view["check_error"], Value::Null);

    // Вторая проверка так скоро — отказ без запроса в сеть.
    let again = owner
        .send(
            axum::http::Method::POST,
            "/api/v1/hub-release/check",
            None,
            None,
        )
        .await;
    assert_eq!(again.status, 429);
    let body: Value = again.json();
    assert_eq!(body["error"]["code"], "too_many_requests");
    assert_eq!(fake.hits(), 1);
}
