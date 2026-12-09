//! Исчерпанный бесплатный лимит провайдера моделей на машине. Бесплатный лимит OpenCode общий для всех
//! бесплатных моделей входа этой машины, а подписка (Go) при этом жива. Запись нужна
//! маршрутизации, чтобы не выбирать бесплатную модель, пока лимит не сбросился.

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

/// Без времени сброса запись живёт час: повторный отказ стоит одного хода.
pub const UNKNOWN_RESET: TimeDelta = TimeDelta::hours(1);

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct FreeTierExhaustion {
    pub harness: String,
    /// Провайдер моделей, чей бесплатный уровень исчерпан: часть id до `/`.
    pub provider: String,
    /// Модель, которая упёрлась в лимит.
    pub model: String,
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
pub async fn record_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, sqlx::Error> {
    let until = resets_at
        .filter(|at| *at > now)
        .unwrap_or(now + UNKNOWN_RESET);
    sqlx::query("delete from free_tier_exhaustions where machine_id=$1 and resets_at<=$2")
        .bind(machine_id)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "insert into free_tier_exhaustions(machine_id,harness,provider,model,resets_at,observed_at)
         values($1,$2,$3,$4,$5,$6)
         on conflict (machine_id,harness,provider)
         do update set model=excluded.model, resets_at=excluded.resets_at,
                       observed_at=excluded.observed_at",
    )
    .bind(machine_id)
    .bind(harness)
    .bind(provider_of(model))
    .bind(model)
    .bind(until)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(until)
}

/// Действующие исчерпания машины.
pub async fn active_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<FreeTierExhaustion>, sqlx::Error> {
    sqlx::query_as(
        "select harness,provider,model,resets_at from free_tier_exhaustions
         where machine_id=$1 and resets_at>$2 order by harness,provider",
    )
    .bind(machine_id)
    .bind(now)
    .fetch_all(&mut *conn)
    .await
}
