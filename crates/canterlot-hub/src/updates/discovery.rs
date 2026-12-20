//! Проверка выпусков: запрос `releases/latest` к GitHub, разбор ответа, хранение в
//! `release_check` и расписание с `Retry-After`.
//!
//! Запрос несёт только `User-Agent: canterlot-hub`: ни версии, ни данных владельца. Условный
//! запрос через ETag не тратит лимит API на каждый период.

use std::{sync::Mutex, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    ApplyStateView, ApplyView, LatestRelease, RunView, UpdaterView, UpdatesView,
    updater_client::{ApplyOutcome, ClientError, Updater},
};
use crate::{
    config::{DeploymentKind, UpdatesConfig},
    idempotency::{self, Begin},
};

/// Период проверки выпусков.
pub const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Разброс поверх периода: установки не должны ходить в GitHub одновременно.
const JITTER: Duration = Duration::from_secs(30 * 60);
/// Срок одного запроса к GitHub.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Ответ `releases/latest` заметно меньше; больше не читаем.
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Заметки выпуска в API: Markdown не больше 32 КиБ.
pub const NOTES_CAP: usize = 32 * 1024;
/// Ручная проверка не чаще раза в минуту.
pub const MANUAL_INTERVAL: Duration = Duration::from_secs(60);
/// Пространство ключа идемпотентности заявки на обновление.
const OPERATION_APPLY: &str = "post_hub_release_apply";
const API_BASE: &str = "https://api.github.com";
const REPO: &str = "Fenicu/canterlot";
const USER_AGENT: &str = "canterlot-hub";

/// Итог одной проверки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Запомнили выпуск.
    Updated,
    /// GitHub ответил 304: значение прежнее.
    NotModified,
    /// Выпуск есть, но показывать его рано (нет файлов или не канонический тег).
    Ignored,
    /// Сеть или ответ GitHub подвели; запомнили код ошибки и оставили прежнее значение.
    Failed,
    /// Проверка выключена или установка не compose.
    Skipped,
}

/// Отказ ручной проверки.
#[derive(Debug)]
pub enum ManualError {
    /// Прошло меньше минуты с прошлой ручной проверки или ещё не вышел `Retry-After`.
    TooSoon,
    Database(sqlx::Error),
}

/// Отказ заявки на обновление.
#[derive(Debug)]
pub enum ApplyError {
    /// Просили не последний известный выпуск или выпуск не новее текущего.
    NotLatest,
    /// Тот же ключ идемпотентности уже занят другим запросом.
    IdempotencyConflict,
    /// Обновлялка не включена или недоступна.
    Updater(ClientError),
    /// Обновлялка отказала своим кодом.
    Refused {
        code: String,
        /// Подробность отказа: имена, без значений окружения.
        detail: Option<String>,
    },
    /// Сохранённый ответ на прежнюю заявку не разобрать.
    Corrupt,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for ApplyError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for ManualError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooSoon => f.write_str("release check requested too soon"),
            Self::Database(error) => write!(f, "release check database: {error}"),
        }
    }
}

/// Ворота проверок в этом процессе: срок `Retry-After` и время ручной проверки.
#[derive(Default)]
struct Gate {
    manual_at: Option<DateTime<Utc>>,
    retry_at: Option<DateTime<Utc>>,
}

/// Строка `release_check`.
#[derive(Debug, sqlx::FromRow)]
struct Stored {
    version: Option<String>,
    published_at: Option<DateTime<Utc>>,
    notes: Option<String>,
    checked_at: DateTime<Utc>,
    etag: Option<String>,
    last_error: Option<String>,
}

/// Проверка выпусков: клиент GitHub, настройка и ворота повторов.
pub struct Checker {
    pool: PgPool,
    client: Option<reqwest::Client>,
    api_base: String,
    deployment: DeploymentKind,
    configured: bool,
    gate: Mutex<Gate>,
    /// Связь с обновлялкой по сокету; пустой сокет означает «не включена».
    updater: Updater,
}

impl Checker {
    pub fn new(pool: PgPool, config: &UpdatesConfig, deployment: DeploymentKind) -> Self {
        let client = crate::tls::client_builder()
            .user_agent(USER_AGENT)
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .ok();
        Self {
            pool,
            client,
            api_base: config
                .base
                .clone()
                .filter(|base| !base.trim().is_empty())
                .unwrap_or_else(|| API_BASE.to_owned()),
            deployment,
            configured: config.check,
            gate: Mutex::new(Gate::default()),
            updater: Updater::new(super::SOCKET_PATH),
        }
    }

    /// Адрес API для стендов и тестов; в бою его не меняют.
    #[cfg(any(test, feature = "testkit"))]
    pub fn with_api_base(mut self, base: String) -> Self {
        self.api_base = base;
        self
    }

    /// Сокет обновлялки для стендов и тестов; в бою он один.
    #[cfg(any(test, feature = "testkit"))]
    pub fn with_updater_socket(mut self, socket: std::path::PathBuf) -> Self {
        self.updater = Updater::new(socket);
        self
    }

    /// Шаг фоновой проверки хода обновления; в тестах короче.
    #[cfg(any(test, feature = "testkit"))]
    pub fn with_updater_poll_interval(mut self, interval: Duration) -> Self {
        self.updater = self.updater.with_poll_interval(interval);
        self
    }

    /// Проверка вообще возможна: включена, установка compose и клиент собрался.
    pub fn enabled(&self) -> bool {
        self.configured && self.deployment == DeploymentKind::Compose && self.client.is_some()
    }

    /// Ответ API: последний выпуск, отметка проверки и состояние обновлялки.
    pub async fn view(&self) -> Result<UpdatesView, sqlx::Error> {
        let row = load(&self.pool).await?;
        let latest = row.as_ref().and_then(|row| {
            Some(LatestRelease {
                version: row.version.clone()?,
                published_at: wire(row.published_at?),
                notes_markdown: row.notes.clone()?,
            })
        });
        let running_sessions: i64 = sqlx::query_scalar(
            "select count(*) from executions
              where state in ('created', 'starting', 'running', 'stopping')",
        )
        .fetch_one(&self.pool)
        .await?;
        let updater = if self.deployment == DeploymentKind::Compose {
            let view = self.updater.view().await;
            if let Err(error) = self.reconcile_requests(&view).await {
                tracing::warn!(
                    kind = "hub_release_apply_reconcile",
                    error = %crate::dberr::describe(&error),
                    "update request bindings were not reconciled"
                );
            }
            view
        } else {
            UpdaterView {
                available: false,
                reason: Some("not_enabled".to_owned()),
                run: None,
                revision: None,
                current: None,
                last: None,
                observed_at: None,
            }
        };
        Ok(UpdatesView {
            current: env!("CARGO_PKG_VERSION").to_owned(),
            check: if self.enabled() { "on" } else { "off" }.to_owned(),
            latest,
            checked_at: row.as_ref().map(|row| wire(row.checked_at)),
            check_error: row.and_then(|row| row.last_error),
            running_sessions: u32::try_from(running_sessions).unwrap_or(u32::MAX),
            updater,
        })
    }

    /// Заявка владельца на обновление: только последний известный выпуск новее текущего.
    ///
    /// Заявка с постоянным `request_id` ложится в ключ идемпотентности до отправки:
    /// потерянный ответ, перезапуск хаба или сбой записи ответа повторяются той же
    /// заявкой, и обновлялка возвращает прежний ход, а не начинает второй.
    pub async fn apply(
        &self,
        owner_id: Uuid,
        key: &str,
        version: &str,
    ) -> Result<ApplyView, ApplyError> {
        if self.deployment != DeploymentKind::Compose {
            return Err(ApplyError::Updater(ClientError::Absent));
        }
        let hash =
            idempotency::request_hash(OPERATION_APPLY, &serde_json::json!({"version": version}));
        let request_id = apply_request_id(owner_id, key);

        for _ in 0..3 {
            let mut conn = self.pool.acquire().await?;
            match idempotency::lookup(&mut conn, owner_id, key, OPERATION_APPLY, &hash).await? {
                Begin::Replay(response) => {
                    drop(conn);
                    return self
                        .replay(response, owner_id, key, version, &request_id)
                        .await;
                }
                Begin::Conflict => return Err(ApplyError::IdempotencyConflict),
                Begin::New => {
                    self.check_target(version).await?;
                    // Номер хода выделяется и сохраняется в ключе до любого вызова обновлялки.
                    let reserved_run_id = Uuid::now_v7().to_string();
                    let pending = serde_json::json!({
                        "request_id": request_id,
                        "version": version,
                        "run_id": reserved_run_id,
                        "confirmed": false,
                    });
                    if idempotency::record(
                        &mut conn,
                        owner_id,
                        key,
                        OPERATION_APPLY,
                        &hash,
                        &pending,
                        None,
                    )
                    .await?
                    {
                        drop(conn);
                        return self
                            .dispatch(owner_id, key, version, &request_id, &reserved_run_id)
                            .await;
                    }
                }
            }
        }
        Err(ApplyError::IdempotencyConflict)
    }

    /// Выпуск ещё не установлен и он новее текущего.
    async fn check_target(&self, version: &str) -> Result<(), ApplyError> {
        let latest = load(&self.pool).await?.and_then(|row| row.version);
        let Some(latest) = latest else {
            return Err(ApplyError::NotLatest);
        };
        if latest != version || !is_newer(version, env!("CARGO_PKG_VERSION")) {
            return Err(ApplyError::NotLatest);
        }
        Ok(())
    }

    /// Повтор по сохранённому ответу: подтверждённая связь отдаётся как есть,
    /// неотправленная заявка уходит снова с тем же `request_id` и выделенным `run_id`,
    /// а старая неполная связь после наблюдения чужого хода требует сверки.
    async fn replay(
        &self,
        response: serde_json::Value,
        owner_id: Uuid,
        key: &str,
        version: &str,
        request_id: &str,
    ) -> Result<ApplyView, ApplyError> {
        if is_confirmed(&response) {
            let Some(run_id) = response.get("run_id").and_then(serde_json::Value::as_str) else {
                return Err(ApplyError::Corrupt);
            };
            return Ok(ApplyView {
                run_id: run_id.to_owned(),
            });
        }
        if response
            .get("ambiguous")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            // Старая сторона могла принять заявку, а локальная связь неполна:
            // повторять её нельзя, пока владелец не сверит исход по месту.
            return Err(ApplyError::Updater(ClientError::Unavailable));
        }
        let Some(stored) = response
            .get("request_id")
            .and_then(serde_json::Value::as_str)
        else {
            return Err(ApplyError::Corrupt);
        };
        if stored != request_id {
            return Err(ApplyError::Corrupt);
        }
        // Заявка ждала повтора: цель могла устареть, пока шёл чужой ход или лежал хаб.
        self.check_target(version).await?;
        let reserved = match response.get("run_id").and_then(serde_json::Value::as_str) {
            Some(run_id) => run_id.to_owned(),
            None => {
                let reserved = Uuid::now_v7().to_string();
                let updated = serde_json::json!({
                    "request_id": request_id,
                    "version": version,
                    "run_id": reserved,
                    "confirmed": false,
                });
                self.store_binding(owner_id, key, &updated).await?;
                reserved
            }
        };
        self.dispatch(owner_id, key, version, request_id, &reserved)
            .await
    }

    async fn dispatch(
        &self,
        owner_id: Uuid,
        key: &str,
        version: &str,
        request_id: &str,
        reserved_run_id: &str,
    ) -> Result<ApplyView, ApplyError> {
        match self
            .updater
            .apply_with_reservation(
                version,
                env!("CARGO_PKG_VERSION"),
                request_id,
                reserved_run_id,
            )
            .await
        {
            Ok(ApplyOutcome::Started { run_id }) => {
                let stored = serde_json::json!({
                    "request_id": request_id,
                    "version": version,
                    "run_id": run_id,
                    "confirmed": true,
                });
                self.store_binding(owner_id, key, &stored).await?;
                Ok(ApplyView { run_id })
            }
            Ok(ApplyOutcome::Refused { code, detail }) => {
                // «Уже идёт» ничего не запустило: заявка остаётся, чтобы повтор после
                // чужого хода ушёл с тем же request_id. Прочие отказы ничего не начали.
                if code != "running" {
                    self.forget_pending(owner_id, key).await;
                }
                Err(ApplyError::Refused { code, detail })
            }
            Err(error) => {
                // Отказ протокола ничего не начал: ключ освобождается. Потерянный ответ
                // мог запустить ход, поэтому заявка остаётся для повтора.
                if matches!(error, ClientError::Rejected) {
                    self.forget_pending(owner_id, key).await;
                }
                Err(ApplyError::Updater(error))
            }
        }
    }

    async fn store_binding(
        &self,
        owner_id: Uuid,
        key: &str,
        response: &serde_json::Value,
    ) -> Result<(), ApplyError> {
        let mut conn = self.pool.acquire().await?;
        idempotency::update_response(&mut conn, owner_id, key, response).await?;
        Ok(())
    }

    async fn forget_pending(&self, owner_id: Uuid, key: &str) {
        let cleared = match self.pool.acquire().await {
            Ok(mut conn) => idempotency::forget(&mut conn, owner_id, key)
                .await
                .map_err(|error| crate::dberr::describe(&error)),
            Err(error) => Err(crate::dberr::describe(&error)),
        };
        if let Err(error) = cleared {
            tracing::warn!(
                kind = "hub_release_apply_key",
                error = %error,
                "refused update left its idempotency key behind"
            );
        }
    }

    /// Сверяет незавершённые связи с наблюдёнными ходами по `request_id`/`run_id`,
    /// а не по цели и времени. Чтение только сохраняет факт связи и никогда не посылает apply.
    async fn reconcile_requests(&self, view: &UpdaterView) -> Result<(), sqlx::Error> {
        let rows: Vec<(Uuid, String, serde_json::Value)> = sqlx::query_as(
            "select owner_id, key, response from idempotency_keys
              where operation = $1",
        )
        .bind(OPERATION_APPLY)
        .fetch_all(&self.pool)
        .await?;
        let candidates: Vec<&RunView> =
            [view.run.as_ref(), view.current.as_ref(), view.last.as_ref()]
                .into_iter()
                .flatten()
                .collect();
        for (owner_id, key, mut response) in rows {
            if is_confirmed(&response) {
                continue;
            }
            let Some(request_id) = response
                .get("request_id")
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            let matching = candidates
                .iter()
                .find(|run| run.request_id.as_deref() == Some(request_id));
            let mut changed = false;
            if let Some(run) = matching {
                response["run_id"] = serde_json::json!(run.id);
                response["confirmed"] = serde_json::json!(true);
                if let Some(object) = response.as_object_mut() {
                    object.remove("ambiguous");
                }
                changed = true;
            } else if !is_explicit_pending(&response) && !candidates.is_empty() {
                // Связь старого образца без подтверждения: наблюдённый ход не называет
                // наш request_id, поэтому тождество по цели и времени не восстанавливаем.
                if response
                    .get("ambiguous")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
                {
                    response["ambiguous"] = serde_json::json!(true);
                    changed = true;
                }
            }
            if changed {
                let mut conn = self.pool.acquire().await?;
                idempotency::update_response(&mut conn, owner_id, &key, &response).await?;
            }
        }
        Ok(())
    }

    /// Адресное чтение состояния заявки с ревизией, текущей и последней операциями
    /// и серверной нижней оценкой прошедшего времени.
    pub async fn request_state(
        &self,
        owner_id: Uuid,
        address: &str,
    ) -> Result<Option<ApplyStateView>, sqlx::Error> {
        let row: Option<(String, serde_json::Value, DateTime<Utc>)> = sqlx::query_as(
            "select key, response, created_at from idempotency_keys
              where owner_id = $1 and operation = $2
                and (response->>'request_id' = $3 or response->>'run_id' = $3)
              order by created_at desc limit 1",
        )
        .bind(owner_id)
        .bind(OPERATION_APPLY)
        .bind(address)
        .fetch_optional(&self.pool)
        .await?;
        let Some((_, response, created_at)) = row else {
            return Ok(None);
        };
        let updater = if self.deployment == DeploymentKind::Compose {
            let view = self.updater.view().await;
            if let Err(error) = self.reconcile_requests(&view).await {
                tracing::warn!(
                    kind = "hub_release_apply_reconcile",
                    error = %crate::dberr::describe(&error),
                    "update request bindings were not reconciled"
                );
            }
            view
        } else {
            UpdaterView {
                available: false,
                reason: Some("not_enabled".to_owned()),
                run: None,
                revision: None,
                current: None,
                last: None,
                observed_at: None,
            }
        };
        let now = Utc::now();
        let request_id = response
            .get("request_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(address)
            .to_owned();
        let version = response
            .get("version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let confirmed = is_confirmed(&response);
        let ambiguous = response
            .get("ambiguous")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let state = if ambiguous {
            "ambiguous"
        } else if confirmed {
            "confirmed"
        } else if response
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .is_some()
        {
            "reserved"
        } else {
            "pending"
        };
        let reserved_run_id = response
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let run_id = if confirmed {
            reserved_run_id.clone()
        } else {
            None
        };
        let matched = [
            updater.current.as_ref(),
            updater.last.as_ref(),
            updater.run.as_ref(),
        ]
        .into_iter()
        .flatten()
        .find(|run| {
            run_id.as_deref() == Some(run.id.as_str())
                || run.request_id.as_deref() == Some(request_id.as_str())
        });
        let revision = matched.and_then(|run| run.revision).or(updater.revision);
        let elapsed_seconds = now.signed_duration_since(created_at).num_seconds().max(0) as u64;
        Ok(Some(ApplyStateView {
            request_id,
            version,
            revision,
            state: state.to_owned(),
            run_id,
            reserved_run_id,
            current: updater.current,
            last: updater.last,
            requested_at: wire(created_at),
            observed_at: wire(now),
            elapsed_seconds,
            elapsed_source: "hub_request_registered".to_owned(),
        }))
    }

    /// Проверка при старте: только если прошлая была больше периода назад.
    pub async fn startup(&self, now: DateTime<Utc>) -> Result<Option<Outcome>, sqlx::Error> {
        if !self.enabled() {
            return Ok(None);
        }
        let stale = match load(&self.pool).await? {
            Some(row) => now.signed_duration_since(row.checked_at) >= period(),
            None => true,
        };
        if !stale {
            return Ok(None);
        }
        self.check(now).await.map(Some)
    }

    /// Ручная проверка владельца: не чаще раза в минуту и не раньше `Retry-After`.
    pub async fn manual(&self, now: DateTime<Utc>) -> Result<(), ManualError> {
        if !self.enabled() {
            return Ok(());
        }
        {
            let mut gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
            if gate.retry_at.is_some_and(|at| now < at) {
                return Err(ManualError::TooSoon);
            }
            let too_soon = gate.manual_at.is_some_and(|at| {
                now.signed_duration_since(at) < TimeDelta::seconds(MANUAL_INTERVAL.as_secs() as i64)
            });
            if too_soon {
                return Err(ManualError::TooSoon);
            }
            gate.manual_at = Some(now);
        }
        self.check(now)
            .await
            .map(|_| ())
            .map_err(ManualError::Database)
    }

    /// Один запрос к GitHub и запись итога. Сбой сети и ответ 403/429/5xx прежнее
    /// значение не стирают: владельцу остаётся известный выпуск и код ошибки.
    pub async fn check(&self, now: DateTime<Utc>) -> Result<Outcome, sqlx::Error> {
        if !self.enabled() {
            return Ok(Outcome::Skipped);
        }
        let Some(client) = &self.client else {
            return Ok(Outcome::Skipped);
        };
        let previous = load(&self.pool).await?;
        let mut request = client
            .get(format!(
                "{}/repos/{REPO}/releases/latest",
                self.api_base.trim_end_matches('/')
            ))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json");
        if let Some(etag) = previous.as_ref().and_then(|row| row.etag.as_deref()) {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(_) => {
                fail(&self.pool, now, "unreachable").await?;
                return Ok(Outcome::Failed);
            }
        };
        let status = response.status();
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if status == reqwest::StatusCode::NOT_MODIFIED {
            touch(&self.pool, now).await?;
            return Ok(Outcome::NotModified);
        }
        if !status.is_success() {
            let retry = retry_after(response.headers(), now);
            if let Some(retry) = retry {
                self.gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .retry_at = Some(retry);
            }
            fail(&self.pool, now, &format!("http_{}", status.as_u16())).await?;
            return Ok(Outcome::Failed);
        }
        let body = match read_body(response).await {
            Ok(body) => body,
            Err(code) => {
                fail(&self.pool, now, code).await?;
                return Ok(Outcome::Failed);
            }
        };
        match parse(&body, now) {
            Ok(Some(release)) => {
                save(&self.pool, &release, etag.as_deref(), now).await?;
                Ok(Outcome::Updated)
            }
            // Выпуск ещё не готов (нет файлов) или тег не тот: прежнее значение остаётся,
            // ошибкой это не считается, а ETag не запоминаем — иначе 304 скрыл бы файлы,
            // загруженные позже.
            Ok(None) => {
                touch(&self.pool, now).await?;
                Ok(Outcome::Ignored)
            }
            Err(code) => {
                fail(&self.pool, now, code).await?;
                Ok(Outcome::Failed)
            }
        }
    }

    /// Фоновая проверка. Одна на установку: замок берёт `singleton`.
    pub async fn run(self: std::sync::Arc<Self>, shutdown: watch::Receiver<bool>) {
        if !self.enabled() {
            return;
        }
        let pool = self.pool.clone();
        crate::singleton::supervise(&pool, "release_check", shutdown, move || {
            let checker = self.clone();
            async move {
                if let Err(error) = checker.startup(Utc::now()).await {
                    tracing::warn!(
                        kind = "release_check_database",
                        error = %crate::dberr::describe(&error),
                        "release check not stored"
                    );
                }
                loop {
                    tokio::time::sleep(checker.pause()).await;
                    match checker.check(Utc::now()).await {
                        Ok(outcome) => tracing::info!(
                            kind = "release_check",
                            outcome = describe(outcome),
                            "release check finished"
                        ),
                        Err(error) => tracing::warn!(
                            kind = "release_check_database",
                            error = %crate::dberr::describe(&error),
                            "release check not stored"
                        ),
                    }
                }
            }
        })
        .await;
    }

    /// Пауза до следующей фоновой проверки: период с разбросом, но не раньше `Retry-After`.
    fn pause(&self) -> Duration {
        let base = INTERVAL + jitter();
        let retry = self
            .gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retry_at;
        match retry {
            Some(at) => {
                let wait = at
                    .signed_duration_since(Utc::now())
                    .to_std()
                    .unwrap_or_default();
                base.max(wait)
            }
            None => base,
        }
    }
}

fn period() -> TimeDelta {
    TimeDelta::seconds(INTERVAL.as_secs() as i64)
}

fn jitter() -> Duration {
    let mut bytes = [0u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return Duration::ZERO;
    }
    Duration::from_millis(u64::from(u32::from_le_bytes(bytes)) % JITTER.as_millis() as u64)
}

fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn load(pool: &PgPool) -> Result<Option<Stored>, sqlx::Error> {
    sqlx::query_as(
        "select version, published_at, notes, checked_at, etag, last_error
           from release_check where id = 1",
    )
    .fetch_optional(pool)
    .await
}

async fn save(
    pool: &PgPool,
    release: &ParsedRelease,
    etag: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into release_check
             (id, version, tag, published_at, notes, checked_at, etag, last_error)
         values (1, $1, $2, $3, $4, $5, $6, null)
         on conflict (id) do update set
             version = excluded.version,
             tag = excluded.tag,
             published_at = excluded.published_at,
             notes = excluded.notes,
             checked_at = excluded.checked_at,
             etag = excluded.etag,
             last_error = null",
    )
    .bind(&release.version)
    .bind(&release.tag)
    .bind(release.published_at)
    .bind(&release.notes)
    .bind(now)
    .bind(etag)
    .execute(pool)
    .await?;
    Ok(())
}

/// Удачная проверка без нового выпуска: отметка времени, ошибка стёрта.
async fn touch(pool: &PgPool, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into release_check (id, checked_at, last_error) values (1, $1, null)
         on conflict (id) do update set
             checked_at = excluded.checked_at,
             last_error = null",
    )
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Неудачная проверка: прежние выпуск и дата остаются.
async fn fail(pool: &PgPool, now: DateTime<Utc>, code: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into release_check (id, checked_at, last_error) values (1, $1, $2)
         on conflict (id) do update set
             checked_at = excluded.checked_at,
             last_error = excluded.last_error",
    )
    .bind(now)
    .bind(code)
    .execute(pool)
    .await?;
    Ok(())
}

async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, &'static str> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_BODY_BYTES {
                    return Err("too_large");
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(_) => return Err("unreachable"),
        }
    }
}

/// `Retry-After` в секундах. Форму с датой GitHub не присылает; её пропускаем.
fn retry_after(headers: &reqwest::header::HeaderMap, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let seconds: i64 = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(now + TimeDelta::seconds(seconds.clamp(0, 24 * 60 * 60)))
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    published_at: Option<DateTime<Utc>>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
}

/// Разобранный выпуск, готовый к записи.
#[derive(Debug)]
struct ParsedRelease {
    version: String,
    tag: String,
    published_at: DateTime<Utc>,
    notes: String,
}

/// Выпуск стоит показывать, только когда готовы его файлы и тег канонический.
/// `Ok(None)` — выпуск не готов; `Err` — ответ не разобрать.
fn parse(body: &[u8], now: DateTime<Utc>) -> Result<Option<ParsedRelease>, &'static str> {
    let release: Release = serde_json::from_slice(body).map_err(|_| "invalid_body")?;
    let Some(version) = canonical_version(&release.tag_name) else {
        return Ok(None);
    };
    let has = |name: &str| release.assets.iter().any(|asset| asset.name == name);
    if !has("SHA256SUMS") || !has("compose.yaml") {
        return Ok(None);
    }
    Ok(Some(ParsedRelease {
        version,
        tag: release.tag_name,
        published_at: release.published_at.unwrap_or(now),
        notes: notes(release.body.as_deref().unwrap_or_default()),
    }))
}

/// `vX.Y.Z` без ведущих нулей, каждая часть не длиннее шести цифр. Возвращает `X.Y.Z`.
fn canonical_version(tag: &str) -> Option<String> {
    let version = tag.strip_prefix('v')?;
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    for part in &parts {
        if part.is_empty()
            || part.len() > 6
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
    }
    Some(version.to_owned())
}

/// Строгая каноническая версия `X.Y.Z` в числа: без ведущих нулей, части до шести цифр.
fn version_parts(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.split('.');
    let mut next = || {
        let part = parts.next()?;
        if part.is_empty()
            || part.len() > 6
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        part.parse().ok()
    };
    let parsed = (next()?, next()?, next()?);
    if parts.next().is_some() {
        return None;
    }
    Some(parsed)
}

/// Обновление только вперёд: цель строго новее установленного.
fn is_newer(candidate: &str, current: &str) -> bool {
    match (version_parts(candidate), version_parts(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

/// Постоянный номер заявки из владельца и ключа идемпотентности: 32 шестнадцатеричных
/// символа, допустимые в контракте обновлялки. Повтор несёт тот же номер.
fn apply_request_id(owner_id: Uuid, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(owner_id.as_bytes());
    hasher.update(b":");
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let mut id = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        write!(&mut id, "{byte:02x}").expect("write to a string cannot fail");
    }
    id
}

/// Заметки выпуска без хвоста «Файлы» и не больше 32 КиБ.
fn notes(text: &str) -> String {
    let text = text
        .rsplit_once("\n### Файлы")
        .map_or(text, |(before, _)| before);
    let text = text.trim_end();
    if text.len() <= NOTES_CAP {
        return text.to_owned();
    }
    let mut end = NOTES_CAP;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim_end().to_owned()
}

fn is_confirmed(response: &serde_json::Value) -> bool {
    match response
        .get("confirmed")
        .and_then(serde_json::Value::as_bool)
    {
        Some(confirmed) => confirmed,
        None => response
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .is_some(),
    }
}

fn is_explicit_pending(response: &serde_json::Value) -> bool {
    response
        .get("confirmed")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
}

/// Сжатый вид выпуска для журнала проверки.
pub(crate) fn describe(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Updated => "updated",
        Outcome::NotModified => "not_modified",
        Outcome::Ignored => "ignored",
        Outcome::Failed => "failed",
        Outcome::Skipped => "skipped",
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn canonical_versions_only() {
        assert_eq!(canonical_version("v1.2.3").as_deref(), Some("1.2.3"));
        assert_eq!(canonical_version("v0.0.0").as_deref(), Some("0.0.0"));
        assert_eq!(
            canonical_version("v123456.1.1").as_deref(),
            Some("123456.1.1")
        );
        for tag in [
            "1.2.3",
            "v1.2",
            "v1.2.3.4",
            "v01.2.3",
            "v1.2.03",
            "v1.2.1234567",
            "v1.2.x",
            "v1..3",
            "v1.2.3-rc1",
        ] {
            assert_eq!(canonical_version(tag), None, "{tag}");
        }
    }

    #[test]
    fn versions_move_only_forward() {
        assert!(is_newer("1.2.4", "1.2.3"));
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.2.3", "1.2.3"));
        assert!(!is_newer("1.2.2", "1.2.3"));
        assert!(!is_newer("v1.2.4", "1.2.3"));
        assert!(!is_newer("1.02.4", "1.2.3"));
        assert!(!is_newer("1.2.3.4", "1.2.3"));
        assert!(!is_newer("9999999.0.0", "1.2.3"));
    }

    #[test]
    fn request_id_is_stable_and_well_formed() {
        let owner = Uuid::nil();
        let id = apply_request_id(owner, "key_one");
        assert_eq!(id, apply_request_id(owner, "key_one"));
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(id, apply_request_id(owner, "key_two"));
        assert_ne!(id, apply_request_id(Uuid::now_v7(), "key_one"));
    }

    #[test]
    fn notes_drop_the_files_trailer() {
        assert_eq!(
            notes("### Добавлено\n\n- Кнопка\n\n### Файлы\n\nСписок"),
            "### Добавлено\n\n- Кнопка"
        );
        assert_eq!(
            notes("### Добавлено\n\n- Кнопка\n"),
            "### Добавлено\n\n- Кнопка"
        );
        // В хвосте «Файлы» заголовок не повторяется, но и без него текст цел.
        assert_eq!(notes("текст"), "текст");
    }

    #[test]
    fn notes_are_capped_on_a_char_boundary() {
        let text = "аб".repeat(40_000);
        let capped = notes(&text);
        assert_eq!(capped.len(), NOTES_CAP);
        assert!(capped.chars().all(|c| c == 'а' || c == 'б'));
        // Обрезка посреди символа не оставляет битых байт: это проверяет сам `String`.
        assert!(capped.is_char_boundary(capped.len()));
    }

    #[test]
    fn release_needs_files_and_a_canonical_tag() {
        let body = r##"{"tag_name":"v1.2.3","published_at":"2026-12-04T09:30:00Z",
            "body":"Заметки","assets":[{"name":"SHA256SUMS"},{"name":"compose.yaml"}]}"##;
        let release = parse(body.as_bytes(), at("2026-12-07T10:00:00Z"))
            .unwrap()
            .unwrap();
        assert_eq!(release.version, "1.2.3");
        assert_eq!(release.tag, "v1.2.3");

        let no_assets = br#"{"tag_name":"v1.2.3","assets":[{"name":"compose.yaml"}]}"#;
        assert!(parse(no_assets, Utc::now()).unwrap().is_none());
        let bad_tag =
            br#"{"tag_name":"v1.02.3","assets":[{"name":"SHA256SUMS"},{"name":"compose.yaml"}]}"#;
        assert!(parse(bad_tag, Utc::now()).unwrap().is_none());
        assert_eq!(parse(b"{", Utc::now()).unwrap_err(), "invalid_body");
    }

    #[test]
    fn retry_after_parses_seconds_only() {
        let now = at("2026-12-07T10:00:00Z");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(
            retry_after(&headers, now),
            Some(now + TimeDelta::seconds(120))
        );
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&headers, now), None);
        headers.remove(reqwest::header::RETRY_AFTER);
        assert_eq!(retry_after(&headers, now), None);
    }
}
