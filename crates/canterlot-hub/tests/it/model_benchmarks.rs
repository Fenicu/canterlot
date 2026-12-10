//! Справочные данные Artificial Analysis: сбор страниц, сбой оставляет прежний
//! снимок, свежий снимок не тратит квоту, ключ не попадает в журнал, и поле
//! `benchmarks` есть только у сопоставленной модели каталога.

use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::Query,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use canterlot_hub::{
    config::ModelBenchmarksConfig,
    http::{self, AppState},
    model_benchmarks::{self, BenchmarkKey, RefreshOutcome, RefreshRefusal, Snapshot},
    testkit::{self, TestClient},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Semaphore, watch};
use tracing_subscriber::fmt::MakeWriter;

const KEY: &str = "fake-artificial-analysis-key-913";

#[derive(Clone)]
struct Fake {
    /// Тело ответа по номеру страницы (с единицы); `None` — страницы нет.
    pages: Arc<Mutex<Vec<Option<String>>>>,
    status: Arc<Mutex<StatusCode>>,
    retry_after: Arc<Mutex<Option<String>>>,
    rate: Arc<Mutex<Option<(String, String)>>>,
    requests: Arc<AtomicUsize>,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            pages: Default::default(),
            status: Arc::new(Mutex::new(StatusCode::OK)),
            retry_after: Default::default(),
            rate: Default::default(),
            requests: Default::default(),
            headers: Default::default(),
        }
    }
}

impl Fake {
    fn page(self, body: &str) -> Self {
        self.pages.lock().unwrap().push(Some(body.to_owned()));
        self
    }

    fn status(self, status: StatusCode) -> Self {
        *self.status.lock().unwrap() = status;
        self
    }

    fn retry_after(self, value: &str) -> Self {
        *self.retry_after.lock().unwrap() = Some(value.to_owned());
        self
    }

    fn rate(self, remaining: &str, reset: &str) -> Self {
        *self.rate.lock().unwrap() = Some((remaining.to_owned(), reset.to_owned()));
        self
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// Локальный API: тело задаёт тест, неверный статус отвечает без страниц.
async fn serve(fake: Fake) -> String {
    let app = Router::new().route(
        "/api/v2/language/models/free",
        get(
            move |Query(query): Query<HashMap<String, String>>, headers: HeaderMap| {
                let fake = fake.clone();
                async move {
                    fake.requests.fetch_add(1, Ordering::SeqCst);
                    fake.headers.lock().unwrap().push(headers);
                    let status = *fake.status.lock().unwrap();
                    let rate = fake.rate.lock().unwrap().clone();
                    let mut response = if !status.is_success() {
                        let retry = fake.retry_after.lock().unwrap().clone();
                        let mut response = (status, String::new()).into_response();
                        if let Some(retry) = retry {
                            response
                                .headers_mut()
                                .insert(header::RETRY_AFTER, retry.parse().unwrap());
                        }
                        response
                    } else {
                        let page: usize = query
                            .get("page")
                            .and_then(|page| page.parse().ok())
                            .unwrap_or(1);
                        let body = fake
                            .pages
                            .lock()
                            .unwrap()
                            .get(page - 1)
                            .cloned()
                            .flatten()
                            .unwrap_or_default();
                        (StatusCode::OK, body).into_response()
                    };
                    if let Some((remaining, reset)) = rate {
                        response
                            .headers_mut()
                            .insert("x-ratelimit-remaining", remaining.parse().unwrap());
                        response
                            .headers_mut()
                            .insert("x-ratelimit-reset", reset.parse().unwrap());
                    }
                    response
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/api/v2/language/models/free")
}

fn key() -> BenchmarkKey {
    BenchmarkKey::new(KEY)
}

fn config(url: String) -> ModelBenchmarksConfig {
    ModelBenchmarksConfig {
        key: Some(key()),
        url,
        refresh_hours: 24,
        ..Default::default()
    }
}

/// Выдуманная модель в форме ответа: значения проверяют разбор, а не данные.
/// `performance` с 10.12.2026 приходит `null`, `pricing` нам больше не нужен.
fn model(slug: &str, index: Option<f64>) -> String {
    json!({
        "id": "00000000-0000-0000-0000-000000000000",
        "slug": slug,
        "name": format!("Model {slug}"),
        "evaluations": {"artificial_analysis_intelligence_index": index},
        "pricing": {"price_1m_input_tokens": 1.5, "price_1m_output_tokens": 4.0},
        "performance": null,
        "performance_v3": {"mean_output_tokens_per_second": 100, "mean_time_to_first_token_seconds": 1.0}
    })
    .to_string()
}

fn page(models: &[String], has_more: bool, total_pages: u32) -> String {
    json!({
        "pagination": {"page": 1, "page_size": 200, "total_pages": total_pages, "has_more": has_more},
        "data": models.iter().map(|model| serde_json::from_str::<Value>(model).unwrap()).collect::<Vec<_>>()
    })
    .to_string()
}

#[tokio::test]
async fn collects_all_pages_and_keeps_only_the_index() {
    let pool = testkit::db().await;
    let fake = Fake::default()
        .page(&page(
            &[model("alpha-one", Some(59.0)), model("beta-two", None)],
            true,
            2,
        ))
        .page(&page(&[model("gamma-three", Some(12.5))], false, 2));
    let url = serve(fake.clone()).await;
    let client = model_benchmarks::client().unwrap();
    let fetched_at = Utc::now();
    let fetched = model_benchmarks::fetch_all(&pool, &client, &url, &key(), fetched_at)
        .await
        .unwrap();
    let models = fetched.models;
    assert_eq!(fetched.pages, 2);
    assert_eq!(
        models
            .iter()
            .map(|model| model.slug.as_str())
            .collect::<Vec<_>>(),
        ["alpha-one", "beta-two", "gamma-three"]
    );
    let alpha = &models[0];
    assert_eq!(alpha.intelligence_index, Some(59.0));
    assert_eq!(alpha.fetched_at, fetched_at);
    assert_eq!(models[1].intelligence_index, None);
    // Две страницы и ровно два запроса.
    assert_eq!(fake.requests(), 2);
    let headers = fake.headers.lock().unwrap();
    assert_eq!(headers[0].get("x-api-key").unwrap(), KEY);
    assert!(!headers[0].contains_key("authorization"));
}

async fn old_snapshot(pool: &PgPool) {
    sqlx::query(
        "insert into model_benchmarks(slug,name,intelligence_index,fetched_at) \
         values('old-model','Old',1.0,now()-interval '2 days')",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn snapshot(pool: &PgPool) -> Vec<(String, Option<f64>)> {
    sqlx::query_as("select slug,intelligence_index from model_benchmarks order by slug")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Место считается по всему снимку: среди моделей с индексом, равные делят место.
#[tokio::test]
async fn rank_is_the_place_among_models_with_an_index() {
    let pool = testkit::db().await;
    for (slug, index) in [
        ("top", Some(60.0)),
        ("tie-a", Some(50.0)),
        ("tie-b", Some(50.0)),
        ("low", Some(40.0)),
        ("no-index", None),
    ] {
        sqlx::query(
            "insert into model_benchmarks(slug,name,intelligence_index,fetched_at) \
             values($1,$1,$2,now())",
        )
        .bind(slug)
        .bind(index)
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut conn = pool.acquire().await.unwrap();
    let snapshot = Snapshot::load(&mut conn).await.unwrap();

    let view = |slug: &str| snapshot.view(slug).unwrap();
    assert_eq!(view("top").intelligence_rank, Some(1));
    // Равные индексы делят место, следующее за ними пропускается: 1, 2, 2, 4.
    assert_eq!(view("tie-a").intelligence_rank, Some(2));
    assert_eq!(view("tie-b").intelligence_rank, Some(2));
    assert_eq!(view("low").intelligence_rank, Some(4));
    for slug in ["top", "tie-a", "tie-b", "low"] {
        assert_eq!(view(slug).ranked_total, Some(4), "{slug}");
    }
    // Без индекса нет ни места, ни общего числа.
    assert_eq!(view("no-index").intelligence_rank, None);
    assert_eq!(view("no-index").ranked_total, None);
    assert!(snapshot.view("missing").is_none());
}

async fn state(pool: &PgPool) -> model_benchmarks::State {
    // Свежее соединение читает только базу: так проверяется, что состояние переживает
    // перезапуск, а не живёт в памяти задачи.
    let mut conn = pool.acquire().await.unwrap();
    model_benchmarks::load_state(&mut conn).await.unwrap()
}

#[tokio::test]
async fn budget_headers_are_stored_and_survive_a_restart() {
    let pool = testkit::db().await;
    let reset = 1_800_000_000;
    let fake = Fake::default().rate("93", &reset.to_string()).page(&page(
        &[model("alpha-one", Some(1.0))],
        false,
        1,
    ));
    let url = serve(fake).await;
    let client = model_benchmarks::client().unwrap();
    model_benchmarks::refresh_once(&pool, &client, &url, &key(), Utc::now())
        .await
        .unwrap();

    let state = state(&pool).await;
    assert_eq!(state.remaining, Some(93));
    assert_eq!(state.reset_at, chrono::DateTime::from_timestamp(reset, 0));
    assert_eq!(state.page_count, Some(1));
    assert!(state.last_error.is_none());
    assert!(state.last_attempt_at.is_some());
}

#[tokio::test]
async fn a_failed_attempt_keeps_the_snapshot_and_reports_the_budget() {
    let pool = testkit::db().await;
    old_snapshot(&pool).await;
    let fake = Fake::default()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .rate("7", "1800000000");
    let url = serve(fake).await;
    let client = model_benchmarks::client().unwrap();
    let error = model_benchmarks::refresh_once(&pool, &client, &url, &key(), Utc::now())
        .await
        .unwrap_err();
    assert_eq!(error.code, "model_benchmarks_http_error");
    assert_eq!(snapshot(&pool).await, [("old-model".to_owned(), Some(1.0))]);
    let state = state(&pool).await;
    assert_eq!(
        state.last_error.as_deref(),
        Some("model_benchmarks_http_error")
    );
    // Заголовки отказа тоже несут остаток квоты: он сохранён.
    assert_eq!(state.remaining, Some(7));
    assert!(state.last_attempt_at.is_some());
    // Число страниц прежнего снимка сбой не затирает.
    assert_eq!(state.page_count, None);
}

#[tokio::test]
async fn http_errors_keep_the_old_snapshot() {
    let pool = testkit::db().await;
    old_snapshot(&pool).await;
    let client = model_benchmarks::client().unwrap();
    for (status, retry) in [
        (StatusCode::UNAUTHORIZED, None),
        (
            StatusCode::TOO_MANY_REQUESTS,
            Some(Duration::from_secs(120)),
        ),
        (StatusCode::INTERNAL_SERVER_ERROR, None),
    ] {
        let mut fake = Fake::default().status(status);
        if retry.is_some() {
            fake = fake.retry_after("120");
        }
        let url = serve(fake).await;
        let error = model_benchmarks::refresh_once(&pool, &client, &url, &key(), Utc::now())
            .await
            .unwrap_err();
        assert_eq!(error.code, "model_benchmarks_http_error", "{status}");
        assert_eq!(error.retry_after, retry, "{status}");
        assert_eq!(
            snapshot(&pool).await,
            [("old-model".to_owned(), Some(1.0))],
            "{status} wiped the snapshot"
        );
    }
}

#[tokio::test]
async fn a_fresh_snapshot_is_not_fetched_again() {
    let pool = testkit::db().await;
    sqlx::query("insert into model_benchmarks(slug,name,fetched_at) values('fresh','Fresh',now())")
        .execute(&pool)
        .await
        .unwrap();
    let fake = Fake::default();
    let url = serve(fake.clone()).await;
    let (shutdown, receiver) = watch::channel(false);
    let (handle, refresh) = model_benchmarks::Handle::channel(true, Duration::from_secs(24 * 3600));
    let task = tokio::spawn(model_benchmarks::run(
        pool.clone(),
        config(url),
        refresh,
        receiver,
    ));
    shutdown.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the task stops on shutdown")
        .unwrap();
    assert_eq!(fake.requests(), 0, "a fresh snapshot burned the quota");
    drop(handle);

    // Старый снимок снова делает запрос нужным.
    sqlx::query("update model_benchmarks set fetched_at=now()-interval '2 days'")
        .execute(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        model_benchmarks::is_due(&mut conn, Duration::from_secs(24 * 3600), Utc::now())
            .await
            .unwrap()
    );
    drop(conn);
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("update model_benchmarks set fetched_at=now()")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(
        !model_benchmarks::is_due(&mut conn, Duration::from_secs(24 * 3600), Utc::now())
            .await
            .unwrap()
    );
}

/// Собирает вывод журнала и подаёт знак, когда в нём появилась ожидаемая строка:
/// тест ждёт событие, а не время.
#[derive(Clone)]
struct Capture {
    bytes: Arc<Mutex<Vec<u8>>>,
    warned: Arc<std::sync::atomic::AtomicBool>,
    seen: Arc<Semaphore>,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            bytes: Default::default(),
            warned: Default::default(),
            seen: Arc::new(Semaphore::new(0)),
        }
    }
}

impl io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut bytes = self.bytes.lock().unwrap();
        bytes.extend_from_slice(buf);
        // Строка лога может прийти несколькими записями: проверяем накопленное.
        if String::from_utf8_lossy(&bytes).contains("model_benchmarks_fetch_failed")
            && !self.warned.swap(true, Ordering::SeqCst)
        {
            self.seen.add_permits(1);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

#[tokio::test]
async fn the_key_never_reaches_the_logs() {
    let pool = testkit::db().await;
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let fake = Fake::default().status(StatusCode::INTERNAL_SERVER_ERROR);
    let url = serve(fake.clone()).await;
    let (shutdown, receiver) = watch::channel(false);
    let (_handle, refresh) =
        model_benchmarks::Handle::channel(true, Duration::from_secs(24 * 3600));
    let task = tokio::spawn(model_benchmarks::run(pool, config(url), refresh, receiver));
    // Ждём строку отказа в журнале, потом останавливаем службу.
    if tokio::time::timeout(Duration::from_secs(20), capture.seen.acquire())
        .await
        .is_err()
    {
        let logs = String::from_utf8(capture.bytes.lock().unwrap().clone()).unwrap();
        panic!(
            "no warning in the log; requests={} logs={logs}",
            fake.requests()
        );
    }
    shutdown.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the task stops on shutdown")
        .unwrap();

    let logs = String::from_utf8(capture.bytes.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("model_benchmarks_fetch_failed"), "{logs}");
    assert!(!logs.contains(KEY), "the key leaked into the logs");
    assert!(!format!("{:?}", key()).contains(KEY));
}

#[tokio::test]
async fn the_api_shows_benchmarks_only_for_a_mapped_model() {
    let pool = testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = uuid::Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'test')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    testkit::seed_catalog(&pool, machine).await;
    sqlx::query(
        "insert into model_benchmarks(slug,name,intelligence_index,fetched_at) values \
         ('synthetic-small','Synthetic Small',59,now()), \
         ('other-model','Other Model',70,now()), \
         ('no-index','No Index',null,now())",
    )
    .execute(&pool)
    .await
    .unwrap();

    let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
    let response = client
        .send(
            axum::http::Method::GET,
            &format!("/api/v1/machines/{machine}"),
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 200);
    let view: Value = response.json();
    let models = view["harnesses"][0]["models"].as_array().unwrap();
    let small = models
        .iter()
        .find(|model| model["id"] == "synthetic-small")
        .unwrap();
    assert_eq!(small["benchmarks"]["intelligence_index"], 59.0);
    // Место считается по всему снимку, а не только по моделям каталога.
    assert_eq!(small["benchmarks"]["intelligence_rank"], 2);
    assert_eq!(small["benchmarks"]["ranked_total"], 2);
    assert_eq!(small["benchmarks"]["source_slug"], "synthetic-small");
    assert_eq!(small["benchmarks"]["source_name"], "Synthetic Small");
    assert!(small["benchmarks"]["fetched_at"].is_string());
    let large = models
        .iter()
        .find(|model| model["id"] == "synthetic-large")
        .unwrap();
    assert!(large.get("benchmarks").is_none());
}

/// Снимок, которому обновление не нужно: плановый цикл спит, пока тест шлёт ручной запрос.
async fn fresh_snapshot(pool: &PgPool) {
    sqlx::query("insert into model_benchmarks(slug,name,fetched_at) values('fresh','Fresh',now())")
        .execute(pool)
        .await
        .unwrap();
}

async fn start(
    pool: &PgPool,
    url: String,
    hours: u64,
) -> (
    model_benchmarks::Handle,
    watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    let (shutdown, receiver) = watch::channel(false);
    let (handle, refresh) =
        model_benchmarks::Handle::channel(true, Duration::from_secs(hours * 3600));
    let mut config = config(url);
    config.refresh_hours = hours;
    let task = tokio::spawn(model_benchmarks::run(
        pool.clone(),
        config,
        refresh,
        receiver,
    ));
    (handle, shutdown, task)
}

async fn stop(shutdown: watch::Sender<bool>, task: tokio::task::JoinHandle<()>) {
    shutdown.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the task stops on shutdown")
        .unwrap();
}

#[tokio::test]
async fn manual_refresh_fetches_once_and_resets_the_schedule() {
    let pool = testkit::db().await;
    fresh_snapshot(&pool).await;
    let fake = Fake::default().page(&page(&[model("alpha-one", Some(59.0))], false, 1));
    let url = serve(fake.clone()).await;
    let (handle, shutdown, task) = start(&pool, url, 3).await;

    let outcome = handle.refresh().await;
    let RefreshOutcome::Done(status) = outcome else {
        panic!("manual refresh was not done: {outcome:?}");
    };
    assert_eq!(fake.requests(), 1);
    assert_eq!(
        snapshot(&pool).await,
        [("alpha-one".to_owned(), Some(59.0))]
    );
    assert!(status.last_error.is_none());
    let next = status.next_refresh_at.expect("next refresh is known");
    let next = chrono::DateTime::parse_from_rfc3339(&next).unwrap();
    assert!(
        next > Utc::now() + chrono::Duration::hours(2),
        "the schedule did not reset: {next}"
    );
    stop(shutdown, task).await;
}

#[tokio::test]
async fn manual_refresh_is_refused_within_ten_minutes() {
    let pool = testkit::db().await;
    fresh_snapshot(&pool).await;
    sqlx::query("update model_benchmarks_state set last_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    let fake = Fake::default().page(&page(&[model("alpha-one", Some(59.0))], false, 1));
    let url = serve(fake.clone()).await;
    let (handle, shutdown, task) = start(&pool, url, 3).await;

    match handle.refresh().await {
        RefreshOutcome::Refused(RefreshRefusal::TooSoon { allowed_at }) => {
            assert!(allowed_at > Utc::now());
        }
        other => panic!("expected too soon, got {other:?}"),
    }
    assert_eq!(fake.requests(), 0);
    stop(shutdown, task).await;
}

#[tokio::test]
async fn manual_refresh_is_refused_when_the_budget_is_low() {
    let pool = testkit::db().await;
    fresh_snapshot(&pool).await;
    // Четыре страницы в снимке, а осталось меньше восьми запросов.
    sqlx::query(
        "update model_benchmarks_state set rate_limit_remaining=7, page_count=4, \
         rate_limit_reset_at=now()+interval '1 hour'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let fake = Fake::default().page(&page(&[model("alpha-one", Some(59.0))], false, 1));
    let url = serve(fake.clone()).await;
    let (handle, shutdown, task) = start(&pool, url, 3).await;

    match handle.refresh().await {
        RefreshOutcome::Refused(RefreshRefusal::BudgetLow { reset_at }) => {
            assert!(reset_at.is_some());
        }
        other => panic!("expected low budget, got {other:?}"),
    }
    assert_eq!(fake.requests(), 0);
    stop(shutdown, task).await;
}

#[tokio::test]
async fn manual_refresh_after_the_budget_reset_is_allowed() {
    let pool = testkit::db().await;
    fresh_snapshot(&pool).await;
    // Остаток мал, но его сброс уже прошёл: квота снова полная.
    sqlx::query(
        "update model_benchmarks_state set rate_limit_remaining=7, page_count=4, \
         rate_limit_reset_at=now()-interval '1 minute'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let fake = Fake::default().page(&page(&[model("alpha-one", Some(59.0))], false, 1));
    let url = serve(fake.clone()).await;
    let (handle, shutdown, task) = start(&pool, url, 3).await;

    let outcome = handle.refresh().await;
    assert!(
        matches!(outcome, RefreshOutcome::Done(_)),
        "refresh after the reset was refused: {outcome:?}"
    );
    assert_eq!(fake.requests(), 1);
    stop(shutdown, task).await;
}

#[tokio::test]
async fn manual_refresh_without_a_key_is_disabled() {
    let handle = model_benchmarks::Handle::default();
    assert_eq!(
        handle.refresh().await,
        RefreshOutcome::Refused(RefreshRefusal::Disabled)
    );
}

#[tokio::test]
async fn a_failed_manual_refresh_keeps_the_snapshot_and_reports_the_error() {
    let pool = testkit::db().await;
    fresh_snapshot(&pool).await;
    let fake = Fake::default().status(StatusCode::INTERNAL_SERVER_ERROR);
    let url = serve(fake.clone()).await;
    let (handle, shutdown, task) = start(&pool, url, 3).await;

    let RefreshOutcome::Done(status) = handle.refresh().await else {
        panic!("a failed fetch answers with the status");
    };
    assert_eq!(
        status.last_error.as_deref(),
        Some("model_benchmarks_http_error")
    );
    assert_eq!(snapshot(&pool).await, [("fresh".to_owned(), None)]);
    stop(shutdown, task).await;
}

#[tokio::test]
async fn two_manual_refreshes_never_fetch_twice() {
    let pool = testkit::db().await;
    fresh_snapshot(&pool).await;
    let fake = Fake::default().page(&page(&[model("alpha-one", Some(59.0))], false, 1));
    let url = serve(fake.clone()).await;
    let (handle, shutdown, task) = start(&pool, url, 3).await;

    let (first, second) = tokio::join!(handle.refresh(), handle.refresh());
    assert_eq!(fake.requests(), 1, "two requests fetched twice");
    let outcomes = [first, second];
    let done = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, RefreshOutcome::Done(_)))
        .count();
    let refused = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, RefreshOutcome::Refused(_)))
        .count();
    assert_eq!((done, refused), (1, 1));
    stop(shutdown, task).await;
}

#[tokio::test]
async fn the_endpoints_report_status_and_refuse_without_a_key() {
    let pool = testkit::db().await;
    let (deps, _dir) = testkit::test_app_deps(pool, testkit::test_http_config(), None).await;
    let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();

    let response = client
        .send(
            axum::http::Method::GET,
            "/api/v1/model-benchmarks",
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 200);
    let status: Value = response.json();
    assert_eq!(status["enabled"], false);
    assert!(status.get("fetched_at").is_none());

    let response = client
        .send(
            axum::http::Method::POST,
            "/api/v1/model-benchmarks/refresh",
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 409);
    let error: Value = response.json();
    assert_eq!(error["error"]["code"], "benchmarks_disabled");
}

#[tokio::test]
async fn an_old_snapshot_is_refreshed_and_replaced() {
    let pool = testkit::db().await;
    old_snapshot(&pool).await;
    let fake = Fake::default().page(&page(&[model("alpha-one", Some(59.0))], false, 1));
    let url = serve(fake).await;
    let client = model_benchmarks::client().unwrap();
    let count = model_benchmarks::refresh_once(&pool, &client, &url, &key(), Utc::now())
        .await
        .unwrap();
    assert_eq!(count, 1);
    let rows = snapshot(&pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "alpha-one");
}
