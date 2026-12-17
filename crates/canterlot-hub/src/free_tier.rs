//! Исчерпанный бесплатный лимит провайдера моделей на машине. Бесплатный лимит OpenCode общий для всех
//! бесплатных моделей входа этой машины, а подписка (Go) при этом жива. Запись нужна
//! маршрутизации, чтобы не выбирать бесплатную модель, пока лимит не сбросился.

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

/// Без времени сброса запись живёт час: повторный отказ стоит одного хода.
pub const UNKNOWN_RESET: TimeDelta = TimeDelta::hours(1);

/// Область старого пути: бесплатные запреты прежних строк не назначаются `owner`.
pub const LEGACY_ACCOUNT: &str = "";

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct FreeTierExhaustion {
    pub harness: String,
    /// Провайдер моделей, чей бесплатный уровень исчерпан: часть id до `/`.
    pub provider: String,
    /// Модель, которая упёрлась в лимит.
    pub model: String,
    /// Учётная запись пары; пусто — отдельная legacy-область старого пути.
    pub account: String,
    pub resets_at: DateTime<Utc>,
}

/// Провайдер модели в каталоге: `opencode/big-pickle` → `opencode`; без `/` пусто.
pub fn provider_of(model: &str) -> &str {
    model.split_once('/').map_or("", |(provider, _)| provider)
}

impl FreeTierExhaustion {
    /// Касается ли исчерпание кандидата: та же модель, либо бесплатная модель того же
    /// провайдера. Бесплатной считается модель с меткой каталога машины или с суффиксом
    /// `-free`: каталог не метит бесплатные модели подписки Go. Платные не затрагиваются.
    pub fn covers(&self, harness: &str, model: &str, free: Option<bool>) -> bool {
        self.harness == harness
            && (self.model == model
                || (self.provider == provider_of(model)
                    && (free == Some(true) || model.ends_with("-free"))))
    }
}

/// Запоминает исчерпание; повторный факт сдвигает сброс. Истёкшие строки машины убираются тут
/// же, отдельной уборки не нужно. Возвращает срок, до которого бесплатный уровень пропускается.
/// Прежний путь пишет и читает только legacy-область `account = ''`.
pub async fn record_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, sqlx::Error> {
    record_scoped_in_tx(
        conn,
        machine_id,
        harness,
        model,
        LEGACY_ACCOUNT,
        resets_at,
        now,
    )
    .await
}

/// Запоминает исчерпание в области учётной записи пары; старый путь остаётся
/// в отдельной legacy-области.
#[allow(clippy::too_many_arguments)]
pub async fn record_scoped_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    account: &str,
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, sqlx::Error> {
    if account != LEGACY_ACCOUNT && !canterlot_proto::limits::valid_account(account) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid free tier account".into(),
        ));
    }
    let until = resets_at
        .filter(|at| *at > now)
        .unwrap_or(now + UNKNOWN_RESET);
    sqlx::query("delete from free_tier_exhaustions where machine_id=$1 and resets_at<=$2")
        .bind(machine_id)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "insert into free_tier_exhaustions(machine_id,harness,provider,model,resets_at,observed_at,account)
         values($1,$2,$3,$4,$5,$6,$7)
         on conflict (machine_id,harness,provider,account)
         do update set model=excluded.model, resets_at=excluded.resets_at,
                       observed_at=excluded.observed_at",
    )
    .bind(machine_id)
    .bind(harness)
    .bind(provider_of(model))
    .bind(model)
    .bind(until)
    .bind(now)
    .bind(account)
    .execute(&mut *conn)
    .await?;
    Ok(until)
}

/// Действующие исчерпания машины в прежней legacy-области.
pub async fn active_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<FreeTierExhaustion>, sqlx::Error> {
    active_scoped_in_tx(conn, machine_id, LEGACY_ACCOUNT, now).await
}

/// Действующие исчерпания машины в области учётной записи.
pub async fn active_scoped_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<Vec<FreeTierExhaustion>, sqlx::Error> {
    if account != LEGACY_ACCOUNT && !canterlot_proto::limits::valid_account(account) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid free tier account".into(),
        ));
    }
    sqlx::query_as(
        "select harness,provider,model,account,resets_at from free_tier_exhaustions
         where machine_id=$1 and account=$2 and resets_at>$3 order by harness,provider",
    )
    .bind(machine_id)
    .bind(account)
    .bind(now)
    .fetch_all(&mut *conn)
    .await
}

/// Перенести ещё активные legacy-запреты подтверждённой области в именованную
/// учётную запись. Исходный `resets_at` сохраняется, уже более длинная блокировка
/// имени не укорачивается, другие подписки и учетные записи не затрагиваются.
pub async fn carry_over_legacy_to_account_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    provider: &str,
    account: &str,
    now: DateTime<Utc>,
) -> Result<usize, sqlx::Error> {
    if !canterlot_proto::limits::valid_account(account) || provider.is_empty() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid free tier carry-over".into(),
        ));
    }
    let rows: Vec<(String, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "select model,resets_at,observed_at from free_tier_exhaustions
          where machine_id=$1 and harness=$2 and provider=$3 and account=$4
            and resets_at>$5
          order by model",
    )
    .bind(machine_id)
    .bind(harness)
    .bind(provider)
    .bind(LEGACY_ACCOUNT)
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    let copied = rows.len();
    for (model, resets_at, observed_at) in rows {
        sqlx::query(
            "insert into free_tier_exhaustions
               (machine_id,harness,provider,model,resets_at,observed_at,account)
             values($1,$2,$3,$4,$5,$6,$7)
             on conflict (machine_id,harness,provider,account)
             do update set
               model=case when excluded.resets_at >= free_tier_exhaustions.resets_at
                          then excluded.model else free_tier_exhaustions.model end,
               resets_at=greatest(free_tier_exhaustions.resets_at, excluded.resets_at),
               observed_at=greatest(free_tier_exhaustions.observed_at, excluded.observed_at)",
        )
        .bind(machine_id)
        .bind(harness)
        .bind(provider)
        .bind(model)
        .bind(resets_at)
        .bind(observed_at)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    }
    Ok(copied)
}
