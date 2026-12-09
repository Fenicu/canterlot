//! Reference data of Artificial Analysis for catalog models: one snapshot in the
//! database, refreshed in the background, and a small view attached to a model in
//! the machines API. The key is optional: without it nothing is fetched.

mod mapping;

use std::{collections::HashMap, fmt, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, Row};
use tokio::sync::watch;
use utoipa::ToSchema;

use crate::config::ModelBenchmarksConfig;

pub use mapping::aa_slug;

pub const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGES: u32 = 50;

/// Ключ API. Не печатается ни в `Debug`, ни в журнал.
#[derive(Clone, Default)]
pub struct BenchmarkKey(String);

impl BenchmarkKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BenchmarkKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BenchmarkKey([redacted])")
    }
}

/// Одна модель снимка: только поля, которые показывает PWA.
#[derive(Clone, Debug, PartialEq)]
pub struct Benchmark {
    pub slug: String,
    pub name: String,
    pub intelligence_index: Option<f64>,
    pub output_tokens_per_second: Option<f64>,
    pub time_to_first_token_seconds: Option<f64>,
    pub price_input_per_1m: Option<f64>,
    pub price_output_per_1m: Option<f64>,
    pub fetched_at: DateTime<Utc>,
}

/// Что API отдаёт у модели каталога. Нет значения — поля нет.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
pub struct BenchmarkView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intelligence_index: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens_per_second: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_to_first_token_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_input_per_1m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_output_per_1m: Option<f64>,
    pub source_slug: String,
    pub source_name: String,
    pub fetched_at: String,
}

impl From<&Benchmark> for BenchmarkView {
    fn from(row: &Benchmark) -> Self {
        Self {
            intelligence_index: row.intelligence_index,
            output_tokens_per_second: row.output_tokens_per_second,
            time_to_first_token_seconds: row.time_to_first_token_seconds,
            price_input_per_1m: row.price_input_per_1m,
            price_output_per_1m: row.price_output_per_1m,
            source_slug: row.slug.clone(),
            source_name: row.name.clone(),
            fetched_at: crate::conversations::time(row.fetched_at),
        }
    }
}

/// Снимок целиком: по нему сопоставляются модели одной машины.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    rows: HashMap<String, Benchmark>,
}

impl Snapshot {
    pub async fn load(conn: &mut PgConnection) -> Result<Self, sqlx::Error> {
        let rows = sqlx::query(
            "select slug,name,intelligence_index,output_tokens_per_second,
                    time_to_first_token_seconds,price_input_per_1m,price_output_per_1m,fetched_at
               from model_benchmarks",
        )
        .fetch_all(conn)
        .await?;
        Ok(Self {
            rows: rows
                .into_iter()
                .map(|row| {
                    let benchmark = Benchmark {
                        slug: row.get("slug"),
                        name: row.get("name"),
                        intelligence_index: row.get("intelligence_index"),
                        output_tokens_per_second: row.get("output_tokens_per_second"),
                        time_to_first_token_seconds: row.get("time_to_first_token_seconds"),
                        price_input_per_1m: row.get("price_input_per_1m"),
                        price_output_per_1m: row.get("price_output_per_1m"),
                        fetched_at: row.get("fetched_at"),
                    };
                    (benchmark.slug.clone(), benchmark)
                })
                .collect(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Слаг для модели каталога; псевдоним разрешается через `resolved`.
    pub fn slug_for(&self, model: &str, resolved: Option<&str>) -> Option<String> {
        let slugs: Vec<&str> = self.rows.keys().map(String::as_str).collect();
        aa_slug(model, resolved, &slugs)
    }

    pub fn view(&self, slug: &str) -> Option<BenchmarkView> {
        self.rows.get(slug).map(BenchmarkView::from)
    }
}

/// Свежий ли снимок: с `fetched_at` не старше `interval` запрос не нужен.
pub async fn is_due(
    conn: &mut PgConnection,
    interval: Duration,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let latest: Option<DateTime<Utc>> =
        sqlx::query_scalar("select max(fetched_at) from model_benchmarks")
            .fetch_one(&mut *conn)
            .await?;
    Ok(match latest {
        None => true,
        Some(fetched_at) => {
            now.signed_duration_since(fetched_at)
                >= chrono::Duration::from_std(interval).unwrap_or(chrono::Duration::MAX)
        }
    })
}

pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    crate::tls::client_builder()
        .user_agent("canterlot-hub")
        .timeout(FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()
}

/// Остаток квоты API из заголовков ответа: `x-ratelimit-remaining` и
/// `x-ratelimit-reset` (unix seconds). Чего нет в ответе, то не меняется.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RateLimit {
    pub remaining: Option<i64>,
    pub reset_at: Option<DateTime<Utc>>,
}

/// Ошибка запроса: короткий код, для 429 пауза из `Retry-After` и остаток квоты.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchError {
    pub code: &'static str,
    pub retry_after: Option<Duration>,
    pub rate: RateLimit,
}

impl FetchError {
    fn new(code: &'static str) -> Self {
        Self {
            code,
            retry_after: None,
            rate: RateLimit::default(),
        }
    }
}

#[derive(Deserialize)]
struct FreePage {
    pagination: Pagination,
    data: Vec<ApiModel>,
}

#[derive(Deserialize)]
struct Pagination {
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    total_pages: u32,
}

#[derive(Deserialize)]
struct ApiModel {
    slug: String,
    name: String,
    #[serde(default)]
    evaluations: Option<Evaluations>,
    #[serde(default)]
    pricing: Option<Pricing>,
    #[serde(default)]
    performance: Option<Performance>,
    #[serde(default)]
    performance_v3: Option<Performance>,
}

#[derive(Deserialize)]
struct Evaluations {
    #[serde(default)]
    artificial_analysis_intelligence_index: Option<f64>,
}

#[derive(Deserialize)]
struct Pricing {
    #[serde(default)]
    price_1m_input_tokens: Option<f64>,
    #[serde(default)]
    price_1m_output_tokens: Option<f64>,
}

#[derive(Deserialize)]
struct Performance {
    #[serde(default)]
    median_output_tokens_per_second: Option<f64>,
    #[serde(default)]
    median_time_to_first_token_seconds: Option<f64>,
    #[serde(default)]
    mean_output_tokens_per_second: Option<f64>,
    #[serde(default)]
    mean_time_to_first_token_seconds: Option<f64>,
}

impl ApiModel {
    fn into_benchmark(self, fetched_at: DateTime<Utc>) -> Benchmark {
        let performance = self.performance_v3.as_ref().or(self.performance.as_ref());
        let speed = performance.and_then(|p| {
            p.mean_output_tokens_per_second
                .or(p.median_output_tokens_per_second)
        });
        let first_token = performance.and_then(|p| {
            p.mean_time_to_first_token_seconds
                .or(p.median_time_to_first_token_seconds)
        });
        Benchmark {
            slug: self.slug,
            name: self.name,
            intelligence_index: self
                .evaluations
                .and_then(|e| e.artificial_analysis_intelligence_index),
            output_tokens_per_second: speed,
            time_to_first_token_seconds: first_token,
            price_input_per_1m: self.pricing.as_ref().and_then(|p| p.price_1m_input_tokens),
            price_output_per_1m: self.pricing.as_ref().and_then(|p| p.price_1m_output_tokens),
            fetched_at,
        }
    }
}

async fn fetch_page(
    client: &reqwest::Client,
    url: &str,
    key: &BenchmarkKey,
    page: u32,
) -> Result<(FreePage, RateLimit), FetchError> {
    let mut response = client
        .get(url)
        .query(&[("page", page.to_string())])
        .header("x-api-key", key.expose())
        .send()
        .await
        .map_err(|_| FetchError::new("model_benchmarks_unreachable"))?;
    let rate = rate_limit(response.headers());
    if !response.status().is_success() {
        let retry_after = (response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS)
            .then(|| retry_after(response.headers()))
            .flatten();
        return Err(FetchError {
            code: "model_benchmarks_http_error",
            retry_after,
            rate,
        });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| FetchError::new("model_benchmarks_unreachable"))?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(FetchError::new("model_benchmarks_too_large"));
        }
        body.extend_from_slice(&chunk);
    }
    let page = serde_json::from_slice(&body).map_err(|_| FetchError::new("model_benchmarks_unreadable"))?;
    Ok((page, rate))
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let text = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let seconds: u64 = text.trim().parse().ok()?;
    Some(Duration::from_secs(seconds.min(24 * 60 * 60)))
}

/// Остаток и сброс квоты из заголовков ответа; битое значение считается отсутствующим.
fn rate_limit(headers: &reqwest::header::HeaderMap) -> RateLimit {
    let number = |name: &str| -> Option<i64> {
        headers.get(name)?.to_str().ok()?.trim().parse().ok()
    };
    RateLimit {
        remaining: number("x-ratelimit-remaining"),
        reset_at: number("x-ratelimit-reset")
            .and_then(|seconds| DateTime::from_timestamp(seconds, 0)),
    }
}

/// Состояние обновления: квота API, последняя попытка и её ошибка.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub remaining: Option<i64>,
    pub reset_at: Option<DateTime<Utc>>,
    /// Страниц в последнем удачном снимке: по нему считается цена полного обновления.
    pub page_count: Option<u32>,
}

pub async fn load_state(conn: &mut PgConnection) -> Result<State, sqlx::Error> {
    let row = sqlx::query(
        "select last_attempt_at,last_error,rate_limit_remaining,rate_limit_reset_at,page_count
           from model_benchmarks_state",
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(State {
        last_attempt_at: row.get("last_attempt_at"),
        last_error: row.get("last_error"),
        remaining: row.get("rate_limit_remaining"),
        reset_at: row.get("rate_limit_reset_at"),
        page_count: row
            .get::<Option<i32>, _>("page_count")
            .and_then(|count| u32::try_from(count).ok()),
    })
}

/// Последний увиденный остаток квоты: пишется после каждой страницы, чтобы перезапуск
/// не забыл израсходованное.
async fn record_rate(pool: &PgPool, rate: RateLimit) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update model_benchmarks_state set
           rate_limit_remaining = coalesce($1, rate_limit_remaining),
           rate_limit_reset_at = coalesce($2, rate_limit_reset_at),
           updated_at = now()",
    )
    .bind(rate.remaining)
    .bind(rate.reset_at)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn record_attempt(
    pool: &PgPool,
    at: DateTime<Utc>,
    error: Option<&str>,
    page_count: Option<u32>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update model_benchmarks_state set
           last_attempt_at = $1,
           last_error = $2,
           page_count = coalesce($3, page_count),
           updated_at = now()",
    )
    .bind(at)
    .bind(error)
    .bind(page_count.map(|count| count as i32))
    .execute(pool)
    .await
    .map(|_| ())
}

/// Что дал полный проход: модели и число страниц.
pub struct FetchOutcome {
    pub models: Vec<Benchmark>,
    pub pages: u32,
}

/// Все страницы одним проходом. Снимок не пишет: сбой оставляет прежний, но остаток
/// квоты из заголовков сохраняется после каждой страницы.
pub async fn fetch_all(
    pool: &PgPool,
    client: &reqwest::Client,
    url: &str,
    key: &BenchmarkKey,
    fetched_at: DateTime<Utc>,
) -> Result<FetchOutcome, FetchError> {
    let mut models = Vec::new();
    let mut page = 1;
    let pages = loop {
        match fetch_page(client, url, key, page).await {
            Ok((body, rate)) => {
                record_rate(pool, rate)
                    .await
                    .map_err(|_| FetchError::new("model_benchmarks_database"))?;
                models.extend(
                    body.data
                        .into_iter()
                        .map(|model| model.into_benchmark(fetched_at)),
                );
                if !body.pagination.has_more
                    || page >= body.pagination.total_pages
                    || page >= MAX_PAGES
                {
                    break page;
                }
                page += 1;
            }
            Err(error) => {
                // Ответ мог принести заголовки квоты: сохраняем их и при ошибке.
                let _ = record_rate(pool, error.rate).await;
                return Err(error);
            }
        }
    };
    Ok(FetchOutcome { models, pages })
}

/// Запрос и замена снимка одной транзакцией. Ошибка запроса базу не трогает,
/// кроме отметки попытки и остатка квоты.
pub async fn refresh_once(
    pool: &PgPool,
    client: &reqwest::Client,
    url: &str,
    key: &BenchmarkKey,
    now: DateTime<Utc>,
) -> Result<usize, FetchError> {
    match fetch_all(pool, client, url, key, now).await {
        Ok(outcome) => {
            store(pool, &outcome.models, now, outcome.pages)
                .await
                .map_err(|_| FetchError::new("model_benchmarks_database"))?;
            Ok(outcome.models.len())
        }
        Err(error) => {
            let _ = record_attempt(pool, now, Some(error.code), None).await;
            Err(error)
        }
    }
}

/// Заменяет снимок и отмечает удачную попытку одной транзакцией.
async fn store(
    pool: &PgPool,
    models: &[Benchmark],
    at: DateTime<Utc>,
    pages: u32,
) -> Result<(), sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query("delete from model_benchmarks")
        .execute(&mut *tx)
        .await?;
    let mut insert = sqlx::QueryBuilder::new(
        "insert into model_benchmarks \
         (slug,name,intelligence_index,output_tokens_per_second,time_to_first_token_seconds,\
          price_input_per_1m,price_output_per_1m,fetched_at) ",
    );
    insert.push_values(models, |mut row, model| {
        row.push_bind(&model.slug)
            .push_bind(&model.name)
            .push_bind(model.intelligence_index)
            .push_bind(model.output_tokens_per_second)
            .push_bind(model.time_to_first_token_seconds)
            .push_bind(model.price_input_per_1m)
            .push_bind(model.price_output_per_1m)
            .push_bind(model.fetched_at);
    });
    insert.build().execute(&mut *tx).await?;
    sqlx::query(
        "update model_benchmarks_state set
           last_attempt_at = $1, last_error = null, page_count = $2, updated_at = now()",
    )
    .bind(at)
    .bind(pages as i32)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Фоновое обновление под advisory lock: второй хаб не тратит квоту.
pub async fn run(pool: PgPool, config: ModelBenchmarksConfig, shutdown: watch::Receiver<bool>) {
    let Some(key) = config.key.clone() else {
        return;
    };
    let client = match client() {
        Ok(client) => client,
        Err(_) => {
            tracing::warn!(
                kind = "model_benchmarks_client_error",
                "model benchmarks client unavailable"
            );
            return;
        }
    };
    let interval = Duration::from_secs(config.refresh_hours.max(1) * 3600);
    let url = config.url.clone();
    let work_shutdown = shutdown.clone();
    let work_pool = pool.clone();
    crate::singleton::supervise(&pool, "model_benchmarks", shutdown, move || {
        let pool = work_pool.clone();
        let client = client.clone();
        let key = key.clone();
        let url = url.clone();
        let mut shutdown = work_shutdown.clone();
        async move {
            loop {
                if *shutdown.borrow() {
                    return;
                }
                let wait = match latest_fetched_at(&pool).await {
                    Ok(Some(fetched_at)) => {
                        let elapsed = Utc::now().signed_duration_since(fetched_at);
                        interval.saturating_sub(elapsed.to_std().unwrap_or_default())
                    }
                    Ok(None) => Duration::ZERO,
                    Err(error) => {
                        tracing::warn!(
                            kind = "model_benchmarks_database",
                            error = %crate::dberr::describe(&error),
                            "model benchmarks snapshot not readable"
                        );
                        interval
                    }
                };
                if !wait.is_zero() {
                    tokio::select! {
                        _ = crate::dispatcher::wait_for_shutdown(&mut shutdown) => return,
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                match refresh_once(&pool, &client, &url, &key, Utc::now()).await {
                    Ok(count) => tracing::info!(
                        kind = "model_benchmarks_refreshed",
                        models = count,
                        "model benchmarks refreshed"
                    ),
                    Err(error) => {
                        tracing::warn!(
                            kind = "model_benchmarks_fetch_failed",
                            reason = error.code,
                            "model benchmarks not refreshed"
                        );
                        let pause = error.retry_after.unwrap_or(interval);
                        tokio::select! {
                            _ = crate::dispatcher::wait_for_shutdown(&mut shutdown) => return,
                            _ = tokio::time::sleep(pause) => {}
                        }
                    }
                }
            }
        }
    })
    .await;
}

async fn latest_fetched_at(pool: &PgPool) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar("select max(fetched_at) from model_benchmarks")
        .fetch_one(pool)
        .await
}
