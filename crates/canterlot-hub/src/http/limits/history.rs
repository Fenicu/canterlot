use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{HistoryParams, Point, ProviderSeries, time};
use crate::{db, limits, model, subscription_registry};

type Sample = (String, DateTime<Utc>, i32);

pub(super) async fn read(
    pool: &PgPool,
    owner_id: Uuid,
    filter: &HistoryParams,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    retention_days: u32,
) -> Result<Vec<ProviderSeries>, sqlx::Error> {
    let mut tx = db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let mut pairs = limits::offered_accounts(&mut tx, owner_id).await?;
    pairs.retain(|(provider, account)| {
        filter
            .provider
            .as_ref()
            .is_none_or(|wanted| wanted == provider)
            && filter
                .account
                .as_ref()
                .is_none_or(|wanted| wanted == account)
    });
    let fallback = pairs.is_empty();
    if fallback && let Some(provider) = &filter.provider {
        pairs.push((
            provider.clone(),
            filter.account.clone().unwrap_or_else(model::owner_account),
        ));
    }
    let mut series = Vec::new();
    for (provider, account) in pairs {
        if subscription_registry::by_id(&provider)
            .is_some_and(|s| !s.windows.contains(&limits::Window::Weekly))
        {
            continue;
        }
        let named = provider == "opencode"
            && crate::quota_lifecycle::is_named_pair_in_tx(&mut tx, owner_id, &provider, &account)
                .await?;
        if named && fallback {
            continue;
        }
        let samples = if named {
            named_samples(&mut tx, owner_id, &account, from, to, retention_days).await?
        } else {
            legacy_samples(&mut tx, &provider, &account, from, to).await?
        };
        let mut five_hour = Vec::new();
        let mut weekly = Vec::new();
        let mut weekly_fable = Vec::new();
        let mut monthly = Vec::new();
        for (window, at, used) in samples {
            let points = match window.as_str() {
                "five_hour" => &mut five_hour,
                "weekly" => &mut weekly,
                "weekly_fable" => &mut weekly_fable,
                "monthly" => &mut monthly,
                _ => continue,
            };
            let used_permille = u16::try_from(used)
                .map_err(|_| sqlx::Error::Protocol("invalid stored limit".into()))?;
            points.push(Point {
                observed_at: time(at),
                used_permille,
                used_pct: f64::from(used_permille) / 10.0,
            });
        }
        series.push(ProviderSeries {
            provider,
            account,
            five_hour,
            weekly,
            weekly_fable,
            monthly: Some(monthly),
        });
    }
    tx.commit().await?;
    Ok(series)
}

async fn legacy_samples(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<Sample>, sqlx::Error> {
    // Проекция именованного опроса другого владельца не относится
    // к прежнему каналу пары с такой же меткой.
    sqlx::query_as(
        "select s.window_kind, s.observed_at, s.used_permille from limit_snapshots s
          where s.provider=$1 and s.account=$2 and s.observed_at >= $3 and s.observed_at < $4
            and s.window_kind in ('five_hour','weekly','weekly_fable','monthly')
            and not (s.provider='opencode' and s.source='poll' and exists (
                select 1 from machines m
                join quota_pair_lifecycle l on l.owner_id=m.owner_id
                   and l.provider=s.provider and l.account=s.account and l.mode='named'
                where m.id=s.machine_id
            ))
          order by s.observed_at,s.id",
    )
    .bind(provider)
    .bind(account)
    .bind(from)
    .bind(to)
    .fetch_all(conn)
    .await
}

async fn named_samples(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    retention_days: u32,
) -> Result<Vec<Sample>, sqlx::Error> {
    // Проекция в limit_snapshots не хранит происхождение замера. Сырые
    // снимки живут дольше проекции, поэтому применяем тот же срок хранения.
    sqlx::query_as(
        "select w.kind, s.worker_fetched_at, w.used_percent * 10
           from quota_pair_lifecycle l
           join go_usage_poll_state p using (owner_id, provider, account)
           join go_usage_snapshots s using (owner_id, provider, account)
           join go_profile_sources d
             on d.machine_id=l.polling_machine_id and d.account=l.account
           join machines m on m.id=d.machine_id and m.owner_id=l.owner_id
           join go_account_revisions r on r.machine_id=d.machine_id and r.account=d.account
           join installation i on i.restore_generation=d.restore_generation
           cross join lateral (values
               ('five_hour', s.rolling_percent),
               ('weekly', s.weekly_percent),
               ('monthly', s.monthly_percent)
           ) w(kind, used_percent)
          where l.owner_id=$1 and l.provider='opencode' and l.account=$2 and l.mode='named'
            and d.source_state='ready' and d.account_revision=r.revision
            and p.source_machine_id=d.machine_id and p.source_profile_id=d.profile_id
            and p.source_binding_revision=d.binding_revision
            and s.source_machine_id=d.machine_id and s.profile_id=d.profile_id
            and s.binding_revision=d.binding_revision and s.source_revision=d.account_revision
            and s.restore_generation=d.restore_generation
            and s.poll_kind='named' and s.activation_epoch=l.activation_epoch
            and s.confirmation_id=l.confirmation_id
            and s.attempt>l.activation_attempt_floor and s.attempt<=p.latest_attempt
            and s.hub_started_at>=l.activation_established_at
            and not exists (
                select 1 from go_profile_sources other
                join machines om on om.id=other.machine_id and om.owner_id=l.owner_id
                where other.account=l.account and other.machine_id<>d.machine_id
            )
            and s.worker_fetched_at >= greatest($3, transaction_timestamp() - $5 * interval '1 day')
            and s.worker_fetched_at < $4
          order by s.worker_fetched_at,s.attempt",
    )
    .bind(owner_id)
    .bind(account)
    .bind(from)
    .bind(to)
    .bind(f64::from(retention_days))
    .fetch_all(conn)
    .await
}
