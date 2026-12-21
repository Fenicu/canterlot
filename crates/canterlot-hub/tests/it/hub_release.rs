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
        Checker::new(
            pool.clone(),
            &UpdatesConfig {
                check,
                ..Default::default()
            },
            kind,
        )
        .with_api_base(base.to_owned()),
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
async fn config_base_replaces_the_github_api() {
    // Адрес источника выпусков приходит из `hub.toml`(`[updates] base`): так стенд и
    // сквозная проверка направляют хаб на локальный сервер, не трогая `with_api_base`.
    let (fake, base) = serve(vec![Reply::release(
        "v1.2.0",
        &["SHA256SUMS", "compose.yaml"],
    )])
    .await;
    let pool = testkit::db().await;
    let checker = Arc::new(Checker::new(
        pool.clone(),
        &UpdatesConfig {
            check: true,
            base: Some(base),
        },
        DeploymentKind::Compose,
    ));

    assert_eq!(checker.check(now()).await.unwrap(), Outcome::Updated);
    assert_eq!(
        stored(&pool).await.unwrap().version.as_deref(),
        Some("1.2.0")
    );
    assert_eq!(fake.hits(), 1);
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

    let anonymous = TestClient::in_process(router.clone())
        .with_header("Origin", testkit::TEST_ORIGIN)
        .with_header("X-Canterlot-Client", "1");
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
            "running_sessions": 0,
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

const APPLY: &str = "/api/v1/hub-release/apply";

/// Следующая версия после текущей хаба: её и предлагает обновлялка.
fn next_version() -> String {
    let mut parts: Vec<u32> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|part| part.parse().expect("canonical package version"))
        .collect();
    parts[2] += 1;
    format!("{}.{}.{}", parts[0], parts[1], parts[2])
}

async fn set_release(pool: &PgPool, version: &str) {
    sqlx::query(
        "insert into release_check(id, version, tag, published_at, notes, checked_at)
         values (1, $1, $2, now(), 'Заметки', now())
         on conflict (id) do update set
             version = excluded.version,
             tag = excluded.tag,
             published_at = excluded.published_at,
             notes = excluded.notes,
             checked_at = excluded.checked_at",
    )
    .bind(version)
    .bind(format!("v{version}"))
    .execute(pool)
    .await
    .unwrap();
}

fn updater_checker(pool: &PgPool, socket: std::path::PathBuf) -> Arc<Checker> {
    Arc::new(
        Checker::new(
            pool.clone(),
            &UpdatesConfig {
                check: true,
                ..Default::default()
            },
            DeploymentKind::Compose,
        )
        .with_updater_socket(socket),
    )
}

async fn owner_router(pool: &PgPool, checker: Arc<Checker>) -> axum::Router {
    let (mut deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    deps.release_check = checker;
    http::router(AppState::new(deps))
}

#[tokio::test]
async fn apply_requires_owner_session_not_agent_token() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let version = next_version();
    set_release(&pool, &version).await;
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let body = Some(json!({"version": version}));

    let anonymous = TestClient::in_process(router.clone())
        .with_header("Origin", testkit::TEST_ORIGIN)
        .with_header("X-Canterlot-Client", "1");
    let denied = anonymous
        .send(axum::http::Method::POST, APPLY, Some("anon"), body.clone())
        .await;
    assert_eq!(denied.status, 401);

    // Токен машины воркера — не сеанс владельца: заголовок не даёт личности.
    let agent = TestClient::in_process(router.clone())
        .with_header("Origin", testkit::TEST_ORIGIN)
        .with_header("X-Canterlot-Client", "1")
        .with_header("Authorization", "Bearer machine-token");
    let denied = agent
        .send(axum::http::Method::POST, APPLY, Some("agent"), body.clone())
        .await;
    assert_eq!(
        denied.status,
        401,
        "{}",
        String::from_utf8_lossy(&denied.body)
    );
    assert!(fake.apply_requests().is_empty());

    // Сеанс владельца без ключа идемпотентности — некорректный запрос.
    let owner = TestClient::in_process(router).as_owner();
    let missing = owner
        .send(axum::http::Method::POST, APPLY, None, body.clone())
        .await;
    assert_eq!(missing.status, 400);
    assert_eq!(missing.json::<Value>()["error"]["code"], "invalid_request");

    let accepted = owner
        .send(axum::http::Method::POST, APPLY, Some("owner"), body)
        .await;
    assert_eq!(accepted.status, 202);
    assert_eq!(accepted.json::<Value>()["run_id"], "run-1");
    assert_eq!(fake.apply_requests().len(), 1);
}

#[tokio::test]
async fn apply_only_latest_and_newer() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();

    for (key, version) in [
        ("older", "0.0.1".to_owned()),
        ("current", env!("CARGO_PKG_VERSION").to_owned()),
        ("not_latest", "999999.999999.999999".to_owned()),
    ] {
        let refused = owner
            .send(
                axum::http::Method::POST,
                APPLY,
                Some(key),
                Some(json!({"version": version})),
            )
            .await;
        assert_eq!(refused.status, 409, "{version}");
        assert_eq!(
            refused.json::<Value>()["error"]["code"],
            "not_latest",
            "{version}"
        );
    }
    assert!(fake.apply_requests().is_empty());

    // Выпуск не новее текущего: даже совпадая с последним, он не обновление.
    set_release(&pool, env!("CARGO_PKG_VERSION")).await;
    let same = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("same"),
            Some(json!({"version": env!("CARGO_PKG_VERSION")})),
        )
        .await;
    assert_eq!(same.status, 409);
    assert_eq!(same.json::<Value>()["error"]["code"], "not_latest");

    set_release(&pool, &latest).await;
    let accepted = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("latest"),
            Some(json!({"version": latest})),
        )
        .await;
    assert_eq!(accepted.status, 202);
    assert_eq!(fake.apply_requests().len(), 1);
}

#[tokio::test]
async fn apply_twice_returns_running() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    fake.set_status(crate::support::updater::status(
        crate::support::updater::run("applying", false),
    ));
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let body = Some(json!({"version": latest}));

    let first = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("tab-one"),
            body.clone(),
        )
        .await;
    assert_eq!(first.status, 202);
    let run_id = first.json::<Value>()["run_id"].clone();

    // Вторая вкладка с другим ключом: обновлялка уже занята и отказывает.
    fake.set_apply(409, json!({"code": "running"}));
    let second = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("tab-two"),
            body.clone(),
        )
        .await;
    assert_eq!(second.status, 409);
    assert_eq!(second.json::<Value>()["error"]["code"], "running");

    // Повтор с тем же ключом возвращает прежний ответ, не трогая обновлялку.
    let replay = owner
        .send(axum::http::Method::POST, APPLY, Some("tab-one"), body)
        .await;
    assert_eq!(replay.status, 202);
    assert_eq!(replay.json::<Value>()["run_id"], run_id);
    assert_eq!(fake.apply_requests().len(), 2);
}

#[tokio::test]
async fn refused_update_carries_the_updater_detail() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    fake.set_apply(
        409,
        json!({"code": "environment_mismatch", "detail": "worker:/workspace"}),
    );
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();

    let refused = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("detail"),
            Some(json!({"version": latest})),
        )
        .await;
    assert_eq!(refused.status, 409);
    let body = refused.json::<Value>();
    assert_eq!(body["error"]["code"], "environment_mismatch");
    // Подробность отказа — имена, а не значения: PWA показывает её владельцу.
    assert_eq!(body["error"]["details"]["detail"], "worker:/workspace");
}

#[tokio::test]
async fn prepare_timeout_is_a_distinct_hub_error() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    fake.set_apply(409, json!({"code": "prepare_timeout"}));
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();

    let refused = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("slow"),
            Some(json!({"version": latest})),
        )
        .await;
    assert_eq!(refused.status, 409);
    assert_eq!(
        refused.json::<Value>()["error"]["code"],
        "prepare_timeout",
        "a preparation timeout must not look like an absent updater"
    );
}

#[tokio::test]
async fn running_refusal_keeps_the_request_for_a_replay() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    fake.set_apply(409, json!({"code": "running"}));
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let body = Some(json!({"version": latest}));

    let busy = owner
        .send(axum::http::Method::POST, APPLY, Some("busy"), body.clone())
        .await;
    assert_eq!(busy.status, 409);
    assert_eq!(busy.json::<Value>()["error"]["code"], "running");
    // «Уже идёт» ничего не запустило: заявка остаётся, и повтор после хода уйдёт
    // с тем же request_id, а не начнётся заново.
    let pending: Option<String> = sqlx::query_scalar(
        "select response::text from idempotency_keys where owner_id=$1 and key=$2",
    )
    .bind(owner_id(&pool).await)
    .bind("busy")
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert!(pending.is_some(), "running refusal forgot its request");

    fake.clear_apply();
    let replay = owner
        .send(axum::http::Method::POST, APPLY, Some("busy"), body)
        .await;
    assert_eq!(replay.status, 202);
    assert_eq!(fake.apply_requests().len(), 2);
}

#[tokio::test]
async fn replay_checks_the_target_before_redispatch() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    fake.set_apply(409, json!({"code": "running"}));
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let body = Some(json!({"version": latest}));

    let busy = owner
        .send(axum::http::Method::POST, APPLY, Some("stale"), body.clone())
        .await;
    assert_eq!(busy.status, 409);

    // Пока шёл чужой ход, вышел выпуск новее: старая заявка при повторе не уходит.
    let mut parts: Vec<u32> = latest.split('.').map(|p| p.parse().unwrap()).collect();
    parts[2] += 1;
    let newer = format!("{}.{}.{}", parts[0], parts[1], parts[2]);
    set_release(&pool, &newer).await;
    fake.clear_apply();

    let replay = owner
        .send(axum::http::Method::POST, APPLY, Some("stale"), body)
        .await;
    assert_eq!(replay.status, 409);
    assert_eq!(replay.json::<Value>()["error"]["code"], "not_latest");
    assert_eq!(fake.apply_requests().len(), 1, "a stale request was sent");
}

#[tokio::test]
async fn updater_absent_reports_not_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    let checker = updater_checker(&pool, dir.path().join("updater.sock"));
    let router = owner_router(&pool, checker.clone()).await;

    let view = checker.view().await.unwrap();
    assert!(!view.updater.available);
    assert_eq!(view.updater.reason.as_deref(), Some("not_enabled"));
    assert_eq!(view.updater.run, None);

    let owner = TestClient::in_process(router).as_owner();
    let refused = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("absent"),
            Some(json!({"version": latest})),
        )
        .await;
    assert_eq!(refused.status, 409);
    assert_eq!(refused.json::<Value>()["error"]["code"], "not_enabled");
}

#[tokio::test]
async fn status_polled_while_running() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    fake.set_status(crate::support::updater::status(
        crate::support::updater::run("applying", false),
    ));
    let pool = testkit::db().await;
    let checker = Arc::new(
        Checker::new(
            pool.clone(),
            &UpdatesConfig {
                check: true,
                ..Default::default()
            },
            DeploymentKind::Compose,
        )
        .with_updater_socket(fake.socket())
        .with_updater_poll_interval(std::time::Duration::from_millis(20)),
    );

    let first = checker.view().await.unwrap();
    assert!(first.updater.available, "{:?}", first.updater.reason);
    assert_eq!(first.updater.run.as_ref().unwrap().state, "applying");
    assert_eq!(fake.status_requests(), 1);

    // Ход идёт: хаб сам спрашивает `/status` ещё раз, без запросов PWA, и видит конец.
    fake.set_status(crate::support::updater::status(
        crate::support::updater::run("done", true),
    ));
    fake.wait_status_requests(2).await;

    let finished = checker.view().await.unwrap();
    assert_eq!(finished.updater.run.as_ref().unwrap().state, "done");
    assert_eq!(
        finished.updater.run.as_ref().unwrap().outcome.as_deref(),
        Some("done")
    );
    assert!(fake.status_requests() >= 2);
}

#[tokio::test]
async fn socket_errors_map_to_unavailable() {
    // Сокет есть, но никто не слушает: отказ соединения — не «не включена».
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("updater.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    drop(listener);
    let pool = testkit::db().await;
    let refused = updater_checker(&pool, path);
    let view = refused.view().await.unwrap();
    assert!(!view.updater.available);
    assert_eq!(view.updater.reason.as_deref(), Some("unavailable"));
    assert_eq!(view.updater.run, None);

    // Чужой протокол в сокете — та же недоступность.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("updater.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            use std::io::Write;
            let _ = stream.write_all(b"not http at all");
        }
    });
    let garbage = updater_checker(&pool, path);
    let view = garbage.view().await.unwrap();
    assert!(!view.updater.available);
    assert_eq!(view.updater.reason.as_deref(), Some("unavailable"));
}

/// `updater.run` — типизированная запись схемы 1: ход и итог отдаются теми же полями,
/// что пишет обновлялка, без свободного текста журнала.
#[tokio::test]
async fn run_view_serializes_running_and_finished_records() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let running = json!({
        "schema": 1,
        "id": "run-42",
        "from": "1.69.0",
        "target": "1.70.0",
        "state": "waiting_init",
        "helper": "canterlot-aio-update-1.70.0-1",
        "steps": [
            {"at": "2026-12-07T10:00:01.000Z", "text": "request accepted: target 1.70.0"},
            {"at": "2026-12-07T10:00:09.000Z", "text": "verified 3 release files"}
        ],
        "outcome": null,
        "error_code": null,
        "sticky_no_restore": false,
        "started_at": "2026-12-07T10:00:00.000Z",
        "finished_at": null
    });
    fake.set_status(crate::support::updater::status(running.clone()));
    let view = updater_checker(&pool, fake.socket()).view().await.unwrap();
    assert_eq!(
        serde_json::to_value(&view.updater).unwrap(),
        json!({"available": true, "reason": null, "run": running})
    );

    let finished = json!({
        "schema": 1,
        "id": "run-42",
        "from": "1.69.0",
        "target": "1.70.0",
        "state": "failed",
        "helper": "canterlot-aio-update-1.70.0-1",
        "steps": [
            {"at": "2026-12-07T10:00:01.000Z", "text": "request accepted: target 1.70.0"},
            {"at": "2026-12-07T10:04:00.000Z", "text": "init failed before migrations"}
        ],
        "outcome": "failed",
        "error_code": "init_failed",
        "sticky_no_restore": true,
        "started_at": "2026-12-07T10:00:00.000Z",
        "finished_at": "2026-12-07T10:04:00.000Z"
    });
    fake.set_status(crate::support::updater::status(finished.clone()));
    let view = updater_checker(&pool, fake.socket()).view().await.unwrap();
    assert_eq!(
        serde_json::to_value(&view.updater).unwrap(),
        json!({"available": true, "reason": null, "run": finished})
    );
}

async fn owner_id(pool: &PgPool) -> uuid::Uuid {
    sqlx::query_scalar("select id from owners limit 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Потерянный ответ обновлялки: заявка с тем же ключом повторяется с тем же
/// `request_id` и получает тот же ход, второго хода нет.
#[tokio::test]
async fn replay_after_lost_response_returns_same_run_id() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let body = Some(json!({"version": latest}));

    fake.drop_response(true);
    let lost = owner
        .send(axum::http::Method::POST, APPLY, Some("lost"), body.clone())
        .await;
    assert_eq!(lost.status, 409);
    assert_eq!(lost.json::<Value>()["error"]["code"], "unavailable");
    let first = fake.apply_requests();
    assert_eq!(first.len(), 1);
    let request_id = first[0]["request_id"]
        .as_str()
        .expect("apply carries a request_id")
        .to_owned();
    assert_eq!(request_id.len(), 32);

    fake.drop_response(false);
    let replay = owner
        .send(axum::http::Method::POST, APPLY, Some("lost"), body)
        .await;
    assert_eq!(replay.status, 202);
    let run_id = replay.json::<Value>()["run_id"].clone();
    let requests = fake.apply_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]["request_id"].as_str(),
        Some(request_id.as_str())
    );
    assert_eq!(fake.run_count(), 1, "one updater run for one request_id");
    assert!(run_id.as_str().is_some_and(|id| id.starts_with("run-")));
}

/// Перезапуск хаба между отправкой заявки и записью ответа: на диске остаётся
/// заявка, повтор несёт тот же `request_id` и получает прежний ход.
#[tokio::test]
async fn hub_restart_before_storing_response_replays_same_request_id() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let body = Some(json!({"version": latest}));

    let first = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("restart"),
            body.clone(),
        )
        .await;
    assert_eq!(first.status, 202);
    let run_id = first.json::<Value>()["run_id"].clone();
    let request_id = fake.apply_requests()[0]["request_id"]
        .as_str()
        .expect("apply carries a request_id")
        .to_owned();

    // Ответ обновлялки не успел лечь в ключ: осталась только заявка.
    let pending = json!({"request_id": request_id, "version": latest});
    sqlx::query("update idempotency_keys set response=$3 where owner_id=$1 and key=$2")
        .bind(owner_id(&pool).await)
        .bind("restart")
        .bind(&pending)
        .execute(&pool)
        .await
        .unwrap();

    // Новый процесс хаба: новый Checker и роутер, но те же база и сокет.
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let replay = owner
        .send(axum::http::Method::POST, APPLY, Some("restart"), body)
        .await;
    assert_eq!(replay.status, 202);
    assert_eq!(replay.json::<Value>()["run_id"], run_id);
    let requests = fake.apply_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]["request_id"].as_str(),
        Some(request_id.as_str())
    );
    assert_eq!(fake.run_count(), 1, "restart does not start a second run");
}

/// Ответ обновлялки разбирает hyper: битые чанки и тело больше 1 МиБ дают
/// `unavailable`, а не панику; паника в фоновой проверке уронила бы весь хаб.
#[tokio::test]
async fn malformed_and_oversized_updater_bodies_are_unavailable() {
    let pool = testkit::db().await;

    let fake = crate::support::updater::FakeUpdater::start().await;
    fake.set_raw(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nZZ\r\nnot-a-chunk\r\n".to_vec(),
    );
    let view = updater_checker(&pool, fake.socket()).view().await.unwrap();
    assert!(!view.updater.available);
    assert_eq!(view.updater.reason.as_deref(), Some("unavailable"));
    assert_eq!(view.updater.run, None);

    let fake = crate::support::updater::FakeUpdater::start().await;
    let mut raw =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2097152\r\n\r\n"
            .to_vec();
    raw.extend(std::iter::repeat_n(b'a', 2 * 1024 * 1024));
    fake.set_raw(raw);
    let view = updater_checker(&pool, fake.socket()).view().await.unwrap();
    assert!(!view.updater.available);
    assert_eq!(view.updater.reason.as_deref(), Some("unavailable"));
    assert_eq!(view.updater.run, None);
}

/// Настоящий чанковый ответ читается новым клиентом.
#[tokio::test]
async fn chunked_updater_status_is_read() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let body = serde_json::to_vec(&crate::support::updater::status(
        crate::support::updater::run("done", true),
    ))
    .unwrap();
    let mut raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Transfer-Encoding: chunked\r\n\r\n"
        .to_vec();
    raw.extend(format!("{:x}\r\n", body.len()).as_bytes());
    raw.extend_from_slice(&body);
    raw.extend_from_slice(b"\r\n0\r\n\r\n");
    fake.set_raw(raw);

    let pool = testkit::db().await;
    let view = updater_checker(&pool, fake.socket()).view().await.unwrap();
    assert!(view.updater.available);
    assert_eq!(view.updater.run.as_ref().unwrap().state, "done");
    assert_eq!(
        view.updater.run.as_ref().unwrap().outcome.as_deref(),
        Some("done")
    );
}

/// `400` обновлялки — понятный код хаба, и ключ освобождается: отказ ничего не начал.
#[tokio::test]
async fn updater_400_is_a_clear_hub_error() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let body = Some(json!({"version": latest}));

    fake.set_apply(400, json!({"code": "bad_request"}));
    let refused = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("protocol"),
            body.clone(),
        )
        .await;
    assert_eq!(refused.status, 409);
    assert_eq!(refused.json::<Value>()["error"]["code"], "updater_rejected");

    fake.clear_apply();
    let retry = owner
        .send(axum::http::Method::POST, APPLY, Some("protocol"), body)
        .await;
    assert_eq!(retry.status, 202);
    assert_eq!(fake.apply_requests().len(), 2);
    assert_eq!(fake.run_count(), 1);
}

/// Адресное чтение состояния заявки: ревизия, текущая и последняя операции, серверный
/// источник ожидания. Чтение не посылает apply и не меняет число ходов обновлялки.
#[tokio::test]
async fn addressed_request_state_exposes_revision_current_last_and_elapsed_source() {
    let fake = crate::support::updater::FakeUpdater::start().await;
    let pool = testkit::db().await;
    let latest = next_version();
    set_release(&pool, &latest).await;
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let accepted = owner
        .send(
            axum::http::Method::POST,
            APPLY,
            Some("addressed"),
            Some(json!({"version": latest})),
        )
        .await;
    assert_eq!(accepted.status, 202);
    let run_id = accepted.json::<Value>()["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let requests = fake.apply_requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].get("run_id").is_none(),
        "an old updater without run reservation must not receive the new field"
    );
    let request_id = requests[0]["request_id"].as_str().unwrap().to_owned();

    let mut active = crate::support::updater::run("applying", false);
    active["id"] = json!(run_id);
    active["request_id"] = json!(request_id);
    active["revision"] = json!(7);
    let mut last = crate::support::updater::run("done", true);
    last["id"] = json!("run-previous");
    last["request_id"] = json!("older-request");
    last["revision"] = json!(3);
    fake.set_status(json!({
        "available": true,
        "reason": null,
        "installed_version": latest,
        "run": active,
        "revision": 7,
        "current": active,
        "last": last,
        "observed_at": "2026-12-07T10:00:00.000Z",
        "run_reservation": true,
    }));

    // Свежий Checker без кеша: так адресное чтение видит только что выставленный снимок.
    let router = owner_router(&pool, updater_checker(&pool, fake.socket())).await;
    let owner = TestClient::in_process(router).as_owner();
    let before = fake.apply_requests().len();
    let state = owner
        .send(
            axum::http::Method::GET,
            &format!("/api/v1/hub-release/requests/{request_id}"),
            None,
            None,
        )
        .await;
    assert_eq!(state.status, 200, "{:?}", state.body);
    let body = state.json::<Value>();
    assert_eq!(body["request_id"], request_id);
    assert_eq!(body["version"], latest);
    assert_eq!(body["state"], "confirmed");
    assert_eq!(body["run_id"], run_id);
    assert_eq!(body["revision"], 7);
    assert_eq!(body["current"]["id"], run_id);
    assert_eq!(body["last"]["id"], "run-previous");
    assert_eq!(body["elapsed_source"], "hub_request_registered");
    assert!(body["elapsed_seconds"].as_u64().is_some());
    assert!(body["requested_at"].is_string());
    assert!(body["observed_at"].is_string());
    assert_eq!(
        fake.apply_requests().len(),
        before,
        "status read sent apply"
    );

    let by_run = owner
        .send(
            axum::http::Method::GET,
            &format!("/api/v1/hub-release/requests/{run_id}"),
            None,
            None,
        )
        .await;
    assert_eq!(by_run.status, 200);
    let missing = owner
        .send(
            axum::http::Method::GET,
            "/api/v1/hub-release/requests/unknown-request",
            None,
            None,
        )
        .await;
    assert_eq!(missing.status, 404);
    assert_eq!(
        fake.apply_requests().len(),
        before,
        "status read sent apply"
    );
}
