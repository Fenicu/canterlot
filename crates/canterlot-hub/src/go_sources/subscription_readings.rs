use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    GoPollFailureView, GoSourcesError, GoWindowStatusView, POLL_FAILURE_CODES, poll_failure,
    wire_time,
};
use crate::config::LimitsConfig;

#[derive(Debug, Serialize)]
pub(crate) struct SubscriptionReading {
    pub(crate) account: String,
    pub(crate) five_hour: Option<RemainingWindow>,
    pub(crate) weekly: Option<RemainingWindow>,
    pub(crate) monthly: Option<RemainingWindow>,
    pub(crate) observed_at: Option<String>,
    pub(crate) age_seconds: Option<i64>,
    pub(crate) last_failure: Option<GoPollFailureView>,
    pub(crate) last_failure_at: Option<String>,
    pub(crate) last_good_retained: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct RemainingWindow {
    pub(crate) remaining_percent: u8,
    pub(crate) resets_at: String,
    pub(crate) status: GoWindowStatusView,
    pub(crate) historical: bool,
}

#[derive(sqlx::FromRow)]
struct ReadingRow {
    account: String,
    observed_at: Option<DateTime<Utc>>,
    received_at: Option<DateTime<Utc>>,
    rolling_percent: Option<i32>,
    rolling_resets_at: Option<DateTime<Utc>>,
    rolling_status: Option<String>,
    weekly_percent: Option<i32>,
    weekly_resets_at: Option<DateTime<Utc>>,
    weekly_status: Option<String>,
    monthly_percent: Option<i32>,
    monthly_resets_at: Option<DateTime<Utc>>,
    monthly_status: Option<String>,
    failure_at: Option<DateTime<Utc>>,
    failure_code: Option<String>,
}

impl ReadingRow {
    fn project(self, now: DateTime<Utc>, limits: &LimitsConfig) -> SubscriptionReading {
        let observation = self
            .observed_at
            .zip(self.received_at)
            .filter(|&(started, received)| started <= received && received <= now);
        let age = observation.map(|(started, _)| now - started);
        let stale = age.is_some_and(|age| age.to_std().is_ok_and(|age| age > limits.stale_after));
        let window = |used: Option<i32>, reset: Option<DateTime<Utc>>, status: Option<&str>| {
            let (_, received) = observation?;
            let used = u8::try_from(used?).ok().filter(|&used| used <= 100)?;
            let reset = reset.filter(|&reset| reset > received)?;
            let status = match status? {
                "ok" => GoWindowStatusView::Ok,
                "rate_limited" => GoWindowStatusView::RateLimited,
                _ => return None,
            };
            Some(RemainingWindow {
                // Источник уже хранит целый процент расхода.
                remaining_percent: 100 - used,
                resets_at: wire_time(reset),
                status,
                historical: stale || reset <= now,
            })
        };
        let five_hour = window(
            self.rolling_percent,
            self.rolling_resets_at,
            self.rolling_status.as_deref(),
        );
        let weekly = window(
            self.weekly_percent,
            self.weekly_resets_at,
            self.weekly_status.as_deref(),
        );
        let monthly = window(
            self.monthly_percent,
            self.monthly_resets_at,
            self.monthly_status.as_deref(),
        );
        let failure_at = self.failure_at.filter(|&at| at <= now);
        let last_failure = failure_at.map(|_| {
            self.failure_code
                .as_deref()
                .map_or(GoPollFailureView::Unavailable, poll_failure)
        });
        SubscriptionReading {
            account: self.account,
            last_good_retained: last_failure.is_some()
                && (five_hour.is_some() || weekly.is_some() || monthly.is_some()),
            five_hour,
            weekly,
            monthly,
            observed_at: observation.map(|(started, _)| wire_time(started)),
            age_seconds: age.map(|age| age.num_seconds()),
            last_failure,
            last_failure_at: failure_at.map(wire_time),
        }
    }
}

/// Показания для уже аутентифицированного владельца. Один оператор чтения
/// связывает жизненный цикл, источник и попытки в одном снимке базы.
pub(crate) async fn read(
    pool: &PgPool,
    owner_id: Uuid,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<Vec<SubscriptionReading>, GoSourcesError> {
    if owner_id.is_nil() {
        return Err(GoSourcesError::Invalid("owner_id"));
    }
    let mut tx =
        crate::db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let rows = read_rows(&mut tx, owner_id).await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|row| row.project(now, limits))
        .collect())
}

async fn read_rows(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<Vec<ReadingRow>, sqlx::Error> {
    let safe_codes: Vec<&str> = POLL_FAILURE_CODES.iter().map(|&(code, _)| code).collect();
    // При повторном опросе происхождение предыдущего сбоя уже вытеснено.
    // Дату сбоя сохраняем, пока текущие замер и повтор относятся к той же
    // активации и источнику. Без происхождения код сбоя скрываем.
    sqlx::query_as(
        "select l.account, s.hub_started_at as observed_at, s.hub_received_at as received_at,
                s.rolling_percent, s.rolling_resets_at, s.rolling_status,
                s.weekly_percent, s.weekly_resets_at, s.weekly_status,
                s.monthly_percent, s.monthly_resets_at, s.monthly_status,
                f.failure_at, f.failure_code
           from quota_pair_lifecycle l
           left join lateral (
               select p.source_machine_id, p.source_profile_id, p.source_binding_revision,
                      p.latest_attempt, p.last_success_attempt, p.last_failure_attempt,
                      p.last_failure_at, p.last_failure_code, p.attempt_provenance_attempt,
                      p.attempt_poll_kind, p.attempt_activation_epoch, p.attempt_confirmation_id,
                      p.attempt_source_revision, d.account_revision, d.restore_generation,
                      case when p.outstanding_attempt=p.latest_attempt
                             and p.attempt_machine_id=p.source_machine_id
                             and p.attempt_profile_id=p.source_profile_id
                             and p.attempt_binding_revision=p.source_binding_revision
                             and p.attempt_restore_generation=d.restore_generation
                           then p.attempt_started_at end as retry_started_at
                 from go_usage_poll_state p
                 join go_profile_sources d on d.machine_id=l.polling_machine_id
                       and d.account=l.account and d.machine_id=p.source_machine_id
                       and d.profile_id=p.source_profile_id
                       and d.binding_revision=p.source_binding_revision
                 join machines m on m.id=d.machine_id and m.owner_id=l.owner_id
                 join go_account_revisions r on r.machine_id=d.machine_id and r.account=d.account
                       and r.revision=d.account_revision
                 join installation i on i.restore_generation=d.restore_generation
                where (p.owner_id,p.provider,p.account)=(l.owner_id,l.provider,l.account)
                  and d.source_state='ready'
                  and not exists (
                      select 1 from go_profile_sources other
                      join machines om on om.id=other.machine_id and om.owner_id=l.owner_id
                      where other.account=l.account and other.machine_id<>d.machine_id
                  )
           ) p on true
           left join go_usage_snapshots s
             on (s.owner_id,s.provider,s.account)=(l.owner_id,l.provider,l.account)
            and s.attempt=p.last_success_attempt and s.attempt<=p.latest_attempt
            and s.poll_kind='named' and s.activation_epoch=l.activation_epoch
            and s.confirmation_id=l.confirmation_id and s.attempt>l.activation_attempt_floor
            and s.hub_started_at>=l.activation_established_at
            and s.source_machine_id=p.source_machine_id and s.profile_id=p.source_profile_id
            and s.binding_revision=p.source_binding_revision and s.source_revision=p.account_revision
            and s.restore_generation=p.restore_generation
           left join lateral (
               select p.last_failure_at as failure_at,
                      case when p.last_failure_attempt=p.attempt_provenance_attempt
                             and p.last_failure_code=any($2)
                           then p.last_failure_code end as failure_code
                where p.attempt_provenance_attempt=p.latest_attempt
                  and (
                      p.last_failure_attempt=p.latest_attempt
                      or (p.last_failure_attempt<p.latest_attempt
                          and p.last_failure_at between s.hub_received_at and p.retry_started_at)
                  )
                  and p.last_failure_attempt>l.activation_attempt_floor
                  and (p.last_success_attempt is null or p.last_failure_attempt>p.last_success_attempt)
                  and p.last_failure_at>=l.activation_established_at
                  and p.attempt_poll_kind='named' and p.attempt_activation_epoch=l.activation_epoch
                  and p.attempt_confirmation_id=l.confirmation_id
                  and p.attempt_source_revision=p.account_revision
           ) f on true
          where l.owner_id=$1 and l.provider='opencode' and l.mode='named'
          order by l.account collate \"C\"",
    )
    .bind(owner_id)
    .bind(safe_codes)
    .fetch_all(conn)
    .await
}
