use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgConnection;
#[cfg(test)]
use sqlx::PgPool;
use uuid::Uuid;

#[cfg(test)]
use super::GoSourcesError;
use super::{GoPollFailureView, GoWindowStatusView, poll_failure, wire_time};
use crate::config::LimitsConfig;
use crate::go_usage::{self, WindowSnapshot, WindowStatus};
use crate::limits::{DirectFailure, DirectMachine, Window};
use crate::limits_forecast::{self, Forecast, RESET_TOLERANCE, Reading};

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GoSubscriptionReading {
    /// Публичная метка строки лимитов.
    pub(crate) account: String,
    /// Объявленные потребители, в порядке имён харнессов.
    pub(crate) harnesses: Vec<GoSubscriptionHarness>,
    /// Есть единственный текущий назначенный источник в состоянии ready.
    pub(crate) source_available: bool,
    #[schema(required = true)]
    pub(crate) five_hour: Option<GoRemainingWindow>,
    #[schema(required = true)]
    pub(crate) weekly: Option<GoRemainingWindow>,
    #[schema(required = true)]
    pub(crate) monthly: Option<GoRemainingWindow>,
    /// Начало замера на хабе, UTC.
    #[schema(required = true)]
    pub(crate) observed_at: Option<String>,
    #[schema(required = true, minimum = 0)]
    pub(crate) age_seconds: Option<i64>,
    #[schema(required = true)]
    pub(crate) last_failure: Option<GoPollFailureView>,
    #[schema(required = true)]
    pub(crate) last_failure_at: Option<String>,
    pub(crate) last_good_retained: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoSubscriptionHarness {
    Opencode,
    Pi,
}

impl GoSubscriptionHarness {
    pub(crate) fn declared(harness: &str) -> Option<Self> {
        match harness {
            "opencode" => Some(Self::Opencode),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GoRemainingWindow {
    #[schema(minimum = 0, maximum = 100)]
    pub(crate) remaining_percent: u8,
    /// Срок сброса этого замера, UTC.
    pub(crate) resets_at: String,
    pub(crate) status: GoWindowStatusView,
    /// Замер устарел по настройке хаба или его срок сброса уже прошёл.
    pub(crate) historical: bool,
}

const WINDOWS: [Window; 3] = [Window::FiveHour, Window::Weekly, Window::Monthly];

pub(crate) fn reading_is_stale(
    observed_at: DateTime<Utc>,
    now: DateTime<Utc>,
    stale_after: std::time::Duration,
) -> bool {
    (now - observed_at)
        .to_std()
        .is_ok_and(|age| age > stale_after)
}

#[derive(sqlx::FromRow)]
pub(crate) struct DeclaredConsumer {
    pub(crate) machine_id: Uuid,
    pub(crate) machine_name: String,
    pub(crate) harness: String,
    pub(crate) ready: bool,
}

#[derive(sqlx::FromRow)]
pub(crate) struct ReadingRow {
    pub(crate) account: String,
    pub(crate) observed_at: Option<DateTime<Utc>>,
    pub(crate) received_at: Option<DateTime<Utc>>,
    pub(crate) fetched_at: Option<DateTime<Utc>>,
    pub(crate) in_flight: bool,
    source_machine_id: Option<Uuid>,
    source_machine_name: Option<String>,
    profile_id: Option<Uuid>,
    binding_revision: Option<Uuid>,
    source_revision: Option<i64>,
    restore_generation: Option<Uuid>,
    activation_epoch: Option<Uuid>,
    confirmation_id: Option<Uuid>,
    attempt: Option<i64>,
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
    retry_after_seconds: Option<i32>,
}

impl ReadingRow {
    pub(crate) fn poller(&self) -> Option<DirectMachine> {
        Some(DirectMachine {
            machine_id: self.source_machine_id?,
            machine_name: self.source_machine_name.clone()?,
        })
    }

    pub(crate) fn failure(&self) -> Option<DirectFailure> {
        Some(DirectFailure {
            at: self.failure_at?,
            code: self
                .failure_code
                .clone()
                .unwrap_or_else(|| "unavailable".into()),
            retry_after_seconds: self
                .retry_after_seconds
                .and_then(|seconds| u32::try_from(seconds).ok()),
        })
    }

    pub(crate) fn windows(&self) -> [Option<WindowSnapshot>; 3] {
        let window = |used: Option<i32>, reset: Option<DateTime<Utc>>, status: Option<&str>| {
            let percent = u8::try_from(used?).ok().filter(|&used| used <= 100)?;
            let received = self.received_at?;
            let resets_at = reset.filter(|&reset| reset > received)?;
            let status = match status? {
                "ok" => WindowStatus::Ok,
                "rate_limited" => WindowStatus::RateLimited,
                _ => return None,
            };
            Some(WindowSnapshot {
                percent,
                resets_at,
                status,
            })
        };
        [
            window(
                self.rolling_percent,
                self.rolling_resets_at,
                self.rolling_status.as_deref(),
            ),
            window(
                self.weekly_percent,
                self.weekly_resets_at,
                self.weekly_status.as_deref(),
            ),
            window(
                self.monthly_percent,
                self.monthly_resets_at,
                self.monthly_status.as_deref(),
            ),
        ]
    }

    pub(crate) async fn consumers(
        &self,
        conn: &mut PgConnection,
        owner_id: Uuid,
    ) -> Result<Vec<DeclaredConsumer>, sqlx::Error> {
        sqlx::query_as(
            "select l.machine_id, m.name as machine_name, l.harness,
                    (l.catalog_state='ready') as ready
               from go_launch_declarations l
               join machines m on m.id=l.machine_id
               join go_profile_sources s
                 on s.machine_id=l.machine_id and s.account=l.account
                and s.profile_id=l.profile_id and s.binding_revision=l.binding_revision
              where m.owner_id=$1 and l.account=$2
              order by m.name, l.machine_id, l.harness",
        )
        .bind(owner_id)
        .bind(&self.account)
        .fetch_all(conn)
        .await
    }

    fn is_stale(&self, now: DateTime<Utc>, limits: &LimitsConfig) -> bool {
        self.observed_at
            .is_some_and(|at| reading_is_stale(at, now, limits.stale_after))
    }

    pub(crate) fn project(
        &self,
        now: DateTime<Utc>,
        limits: &LimitsConfig,
        consumers: &[DeclaredConsumer],
    ) -> GoSubscriptionReading {
        let mut harnesses: Vec<_> = consumers
            .iter()
            .filter_map(|consumer| GoSubscriptionHarness::declared(&consumer.harness))
            .collect();
        harnesses.sort_unstable();
        harnesses.dedup();

        let age = self.observed_at.map(|started| now - started);
        let stale = self.is_stale(now, limits);
        let [five_hour, weekly, monthly] = self.windows().map(|window| {
            window.map(|window| GoRemainingWindow {
                remaining_percent: 100 - window.percent,
                resets_at: wire_time(window.resets_at),
                status: match window.status {
                    WindowStatus::Ok => GoWindowStatusView::Ok,
                    WindowStatus::RateLimited => GoWindowStatusView::RateLimited,
                },
                historical: stale || window.resets_at <= now,
            })
        });
        let last_failure = self.failure_at.map(|_| {
            self.failure_code
                .as_deref()
                .map_or(GoPollFailureView::Unavailable, poll_failure)
        });
        GoSubscriptionReading {
            account: self.account.clone(),
            harnesses,
            source_available: self.source_machine_id.is_some(),
            last_good_retained: last_failure.is_some()
                && (five_hour.is_some() || weekly.is_some() || monthly.is_some()),
            five_hour,
            weekly,
            monthly,
            observed_at: self.observed_at.map(wire_time),
            age_seconds: age.map(|age| age.num_seconds().max(0)),
            last_failure,
            last_failure_at: self.failure_at.map(wire_time),
        }
    }

    fn history_anchor(&self, owner_id: Uuid) -> Option<HistoryAnchor<'_>> {
        Some(HistoryAnchor {
            owner_id,
            provider: "opencode",
            account: &self.account,
            activation_epoch: self.activation_epoch?,
            confirmation_id: self.confirmation_id?,
            machine_id: self.source_machine_id?,
            profile_id: self.profile_id?,
            binding_revision: self.binding_revision?,
            source_revision: self.source_revision?,
            restore_generation: self.restore_generation?,
            attempt: self.attempt?,
            started_at: self.observed_at?,
            fetched_at: self.fetched_at?,
        })
    }

    pub(crate) async fn forecasts(
        &self,
        conn: &mut PgConnection,
        owner_id: Uuid,
        windows: &[Option<WindowSnapshot>; 3],
        now: DateTime<Utc>,
        limits: &LimitsConfig,
    ) -> Result<[Option<Forecast>; 3], sqlx::Error> {
        let Some(anchor) = self
            .history_anchor(owner_id)
            .filter(|_| !self.is_stale(now, limits))
        else {
            return Ok([None, None, None]);
        };
        let windows = windows
            .each_ref()
            .map(|window| window.as_ref().filter(|w| w.resets_at > now));
        forecast_windows(conn, &anchor, windows, now).await
    }
}

/// Показания для уже аутентифицированного владельца. Один оператор чтения
/// связывает жизненный цикл, источник и попытки в одном снимке базы.
#[cfg(test)]
pub(crate) async fn read(
    pool: &PgPool,
    owner_id: Uuid,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<Vec<GoSubscriptionReading>, GoSourcesError> {
    if owner_id.is_nil() {
        return Err(GoSourcesError::Invalid("owner_id"));
    }
    let mut tx =
        crate::db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let rows = read_rows(&mut tx, owner_id, None, now).await?;
    let mut readings = Vec::with_capacity(rows.len());
    for row in rows {
        let consumers = row.consumers(&mut tx, owner_id).await?;
        readings.push(row.project(now, limits, &consumers));
    }
    tx.commit().await?;
    Ok(readings)
}

/// Один снимок происхождения для обеих форм показа. Список пар уже отобран
/// вызывающим кодом по видимости и фильтрам.
pub(crate) async fn read_rows(
    conn: &mut PgConnection,
    owner_id: Uuid,
    accounts: Option<&[String]>,
    now: DateTime<Utc>,
) -> Result<Vec<ReadingRow>, sqlx::Error> {
    // При повторном опросе происхождение предыдущего сбоя уже вытеснено.
    // Дату сбоя сохраняем, пока текущие замер и повтор относятся к той же
    // активации и источнику. Без происхождения код сбоя скрываем.
    sqlx::query_as(
        "select l.account, s.hub_started_at as observed_at, s.hub_received_at as received_at,
                s.worker_fetched_at as fetched_at, s.attempt, s.activation_epoch, s.confirmation_id,
                d.machine_id as source_machine_id, d.name as source_machine_name,
                d.profile_id, d.binding_revision, d.account_revision as source_revision,
                d.restore_generation,
                s.rolling_percent, s.rolling_resets_at, s.rolling_status,
                s.weekly_percent, s.weekly_resets_at, s.weekly_status,
                s.monthly_percent, s.monthly_resets_at, s.monthly_status,
                f.failure_at, f.failure_code, f.retry_after_seconds,
                (retry.started_at is not null) as in_flight
           from quota_pair_lifecycle l
           left join go_usage_poll_state p using (owner_id, provider, account)
           left join lateral (
               select d.machine_id, m.name, d.profile_id, d.binding_revision,
                      d.account_revision, d.restore_generation
                 from go_profile_sources d
                 join machines m on m.id=d.machine_id and m.owner_id=l.owner_id
                 join go_account_revisions r on r.machine_id=d.machine_id and r.account=d.account
                       and r.revision=d.account_revision
                 join installation i on i.restore_generation=d.restore_generation
                where d.machine_id=l.polling_machine_id and d.account=l.account
                  and d.source_state='ready'
                  and (p.source_machine_id is null or
                       (p.source_machine_id,p.source_profile_id,p.source_binding_revision)=
                       (d.machine_id,d.profile_id,d.binding_revision))
                  and not exists (
                      select 1 from go_profile_sources other
                      join machines om on om.id=other.machine_id and om.owner_id=l.owner_id
                      where other.account=l.account and other.machine_id<>d.machine_id
                  )
           ) d on true
           left join go_usage_snapshots s
             on (s.owner_id,s.provider,s.account)=(l.owner_id,l.provider,l.account)
            and s.attempt=p.last_success_attempt and s.attempt<=p.latest_attempt
            and s.poll_kind='named' and s.activation_epoch=l.activation_epoch
            and s.confirmation_id=l.confirmation_id and s.attempt>l.activation_attempt_floor
            and s.hub_started_at>=l.activation_established_at
            and s.hub_started_at<=s.hub_received_at and s.hub_received_at<=$3
            and s.source_machine_id=d.machine_id and s.profile_id=d.profile_id
            and s.binding_revision=d.binding_revision and s.source_revision=d.account_revision
            and s.restore_generation=d.restore_generation
           left join lateral (
               select p.attempt_started_at as started_at
                where p.outstanding_attempt=p.latest_attempt
                  and p.attempt_machine_id=d.machine_id and p.attempt_profile_id=d.profile_id
                  and p.attempt_binding_revision=d.binding_revision
                  and p.attempt_restore_generation=d.restore_generation
                  and p.attempt_provenance_attempt=p.latest_attempt
                  and p.attempt_poll_kind='named' and p.attempt_activation_epoch=l.activation_epoch
                  and p.attempt_confirmation_id=l.confirmation_id
                  and p.attempt_source_revision=d.account_revision
                  and p.latest_attempt>l.activation_attempt_floor
                  and p.attempt_started_at between l.activation_established_at and $3
           ) retry on true
           left join lateral (
               select p.last_failure_at as failure_at,
                      case when p.last_failure_attempt=p.attempt_provenance_attempt
                           then p.last_failure_code end as failure_code,
                      case when p.last_failure_attempt=p.attempt_provenance_attempt
                           then p.last_failure_retry_after_seconds end as retry_after_seconds
                where p.attempt_provenance_attempt=p.latest_attempt
                  and (
                      p.last_failure_attempt=p.latest_attempt
                      or (p.last_failure_attempt<p.latest_attempt
                          and p.last_failure_at between s.hub_received_at and retry.started_at)
                  )
                  and p.last_failure_attempt>l.activation_attempt_floor
                  and (p.last_success_attempt is null or p.last_failure_attempt>p.last_success_attempt)
                  and p.last_failure_at between l.activation_established_at and $3
                  and p.attempt_poll_kind='named' and p.attempt_activation_epoch=l.activation_epoch
                  and p.attempt_confirmation_id=l.confirmation_id
                  and p.attempt_source_revision=d.account_revision
                  and p.source_machine_id=d.machine_id and p.source_profile_id=d.profile_id
                  and p.source_binding_revision=d.binding_revision
           ) f on true
          where l.owner_id=$1 and l.provider='opencode' and l.mode='named'
            and ($2::text[] is null or l.account=any($2))
          order by l.account collate \"C\"",
    )
    .bind(owner_id)
    .bind(accounts)
    .bind(now)
    .fetch_all(conn)
    .await
}

pub(crate) struct HistoryAnchor<'a> {
    pub(crate) owner_id: Uuid,
    pub(crate) provider: &'a str,
    pub(crate) account: &'a str,
    pub(crate) activation_epoch: Uuid,
    pub(crate) confirmation_id: Uuid,
    pub(crate) machine_id: Uuid,
    pub(crate) profile_id: Uuid,
    pub(crate) binding_revision: Uuid,
    pub(crate) source_revision: i64,
    pub(crate) restore_generation: Uuid,
    pub(crate) attempt: i64,
    pub(crate) started_at: DateTime<Utc>,
    pub(crate) fetched_at: DateTime<Utc>,
}

pub(crate) async fn forecast_windows(
    conn: &mut PgConnection,
    anchor: &HistoryAnchor<'_>,
    windows: [Option<&WindowSnapshot>; 3],
    now: DateTime<Utc>,
) -> Result<[Option<Forecast>; 3], sqlx::Error> {
    let resets = windows.map(|window| window.map(|w| w.resets_at));
    if resets.iter().all(Option::is_none) {
        return Ok([None, None, None]);
    }
    // История ограничена текущей активацией и совпадающим окном. Время
    // воркера задаёт темп только после проверки порядка попыток и времён хаба.
    let rows: Vec<(i32, i32, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "select w.idx, w.percent, w.resets_at, s.worker_fetched_at
           from go_usage_snapshots s
           join quota_pair_lifecycle l using (owner_id, provider, account)
           cross join lateral (values
               (1,s.rolling_percent,s.rolling_resets_at),
               (2,s.weekly_percent,s.weekly_resets_at),
               (3,s.monthly_percent,s.monthly_resets_at)
           ) w(idx,percent,resets_at)
          where s.owner_id=$1 and s.provider=$2 and s.account=$3
            and s.poll_kind='named' and l.mode='named'
            and s.activation_epoch=$4 and l.activation_epoch=$4
            and s.confirmation_id=$5 and l.confirmation_id=$5
            and s.source_machine_id=$6 and l.polling_machine_id=$6
            and s.profile_id=$7 and s.binding_revision=$8
            and s.source_revision=$9 and s.restore_generation=$10
            and s.attempt > l.activation_attempt_floor and s.attempt < $11
            and s.hub_started_at >= l.activation_established_at
            and s.hub_started_at <= s.hub_received_at and s.hub_received_at <= $12
            and s.worker_fetched_at < $13
            and s.worker_fetched_at between
                s.hub_started_at - $14 * interval '1 second'
                and s.hub_received_at + $14 * interval '1 second'
            and w.resets_at between
                ($15::timestamptz[])[w.idx] - $16 * interval '1 second'
                and ($15::timestamptz[])[w.idx] + $16 * interval '1 second'
          order by s.attempt",
    )
    .bind(anchor.owner_id)
    .bind(anchor.provider)
    .bind(anchor.account)
    .bind(anchor.activation_epoch)
    .bind(anchor.confirmation_id)
    .bind(anchor.machine_id)
    .bind(anchor.profile_id)
    .bind(anchor.binding_revision)
    .bind(anchor.source_revision)
    .bind(anchor.restore_generation)
    .bind(anchor.attempt)
    .bind(anchor.started_at)
    .bind(anchor.fetched_at)
    .bind(go_usage::GO_POLL_CLOCK_SKEW_SECS as f64)
    .bind(&resets[..])
    .bind(RESET_TOLERANCE.num_seconds() as f64)
    .fetch_all(conn)
    .await?;
    let mut history: [Vec<Reading>; 3] = Default::default();
    for (index, percent, resets_at, observed_at) in rows {
        history[(index - 1) as usize].push(Reading {
            used_permille: u16::try_from(percent)
                .map_err(|_| sqlx::Error::Protocol("invalid go usage percent".into()))?
                * 10,
            resets_at: Some(resets_at),
            observed_at,
        });
    }
    Ok(std::array::from_fn(|index| {
        let window = windows[index]?;
        let reading = Reading {
            used_permille: u16::from(window.percent) * 10,
            resets_at: Some(window.resets_at),
            observed_at: anchor.fetched_at,
        };
        limits_forecast::forecast(WINDOWS[index], reading, &history[index], now)
    }))
}
