//! Планировщик и транспорт прямого опроса OpenCode Go на хабе.
//!
//! Модуль ведёт только обозначенные в 0202 источники: периодический срок, ручную и
//! послетуровую потребность, повтор после сбоя. Начало попытки фиксируется в базе под
//! утверждённым порядком замков (машина, затем пара, затем состояние), а сообщение
//! уходит в управляющий поток только после COMMIT. Ответы приходят отдельным
//! сообщением `GoUsagePollResult` и не используют заменяемый слот `LimitsReport`.

use std::{sync::Arc, time::Duration};

use canterlot_proto::limits::valid_go_usage_poll_result;
use canterlot_proto::worker::v1::{
    ControlDown, GoUsagePollFailureCode, GoUsagePollResult, control_down,
};
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::config::LimitsConfig;
use crate::session::{CAPABILITY_GO_USAGE_POLL_V1, Registry};

use super::state::{
    ExpiredPollCandidate, InvalidatedPoll, PollReplyTrust, PollScanCandidate, PollStartRequest,
    RecordedPollReply, expire_poll_attempt_in_tx, invalidate_all_outstanding_in_tx,
    invalidate_connection_attempts_in_tx, load_poll_state_in_tx, lock_poll_pair_in_tx,
    poll_scan_page_in_tx, record_reply_checked_with_limits_in_tx, start_scheduled_poll_in_tx,
};
use super::{AuthenticatedConnection, PollStart, StartedPoll};

/// Целевой фон прямого опроса пары в Авто, пока сервис не ограничил частоту.
pub const GO_USAGE_AUTO_TARGET: Duration = Duration::from_secs(240);
/// Столько одновременных попыток опроса держит одно управляющее соединение.
pub const MAX_GO_USAGE_POLL_RESERVATIONS: usize = 4;
/// Окно, в пределах которого массовые 429/5xx считаются одной серией для общего темпа.
const SERVICE_FAILURE_PACE_WINDOW_SECS: i64 = 600;

/// Настройки фонового цикла; боевой выключатель объявления и выдачи остаётся у
/// вызывающего (по умолчанию в производстве цикл и возможность не включены).
#[derive(Clone, Debug)]
pub struct GoUsageSchedulerConfig {
    pub tick: Duration,
    pub periodic_target: Duration,
    pub reply_timeout: Duration,
    pub candidate_limit: i64,
    pub startup_invalidate: bool,
    /// Верхняя граница детерминированного разброса повторов после 429/5xx.
    pub failure_jitter: Duration,
}

impl Default for GoUsageSchedulerConfig {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(5),
            periodic_target: GO_USAGE_AUTO_TARGET,
            reply_timeout: Duration::from_secs(30),
            candidate_limit: 32,
            startup_invalidate: true,
            failure_jitter: Duration::from_secs(5),
        }
    }
}

/// Зависимости фоновой службы, которые передаёт `Background`.
#[derive(Clone)]
pub struct GoUsageBackground {
    pub config: GoUsageSchedulerConfig,
    pub limits: Arc<LimitsConfig>,
    pub restore_generation: Uuid,
}

/// Итог одного прохода планировщика для наблюдения и проверок.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    pub dispatched: usize,
    pub expired: usize,
    pub skipped: usize,
}

/// Планировщик опроса; держит базу, реестр и настройки, но не соединяется с провайдерами.
pub struct GoUsageScheduler {
    pool: PgPool,
    registry: Registry,
    limits: Arc<LimitsConfig>,
    restore_generation: Uuid,
    config: GoUsageSchedulerConfig,
}

impl GoUsageScheduler {
    pub fn new(
        pool: PgPool,
        registry: Registry,
        limits: Arc<LimitsConfig>,
        restore_generation: Uuid,
        config: GoUsageSchedulerConfig,
    ) -> Self {
        Self {
            pool,
            registry,
            limits,
            restore_generation,
            config,
        }
    }

    /// Снять незавершённые попытки, пережившие перезапуск хаба.
    pub async fn startup_invalidate(&self, now: DateTime<Utc>) -> Result<usize, sqlx::Error> {
        let mut tx = crate::db::begin(&self.pool).await?;
        let invalidated = invalidate_all_outstanding_in_tx(&mut tx, now).await?;
        tx.commit().await?;
        Ok(invalidated.len())
    }

    /// Инвалидировать попытки конкретного отсоединённого управляющего соединения.
    pub async fn disconnect_connection(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Vec<InvalidatedPoll>, sqlx::Error> {
        let mut tx = crate::db::begin(&self.pool).await?;
        sqlx::query("select id from machines where id=$1 for no key update")
            .bind(machine_id)
            .fetch_optional(&mut *tx)
            .await?;
        let invalidated =
            invalidate_connection_attempts_in_tx(&mut tx, machine_id, connection_id, now).await?;
        tx.commit().await?;
        Ok(invalidated)
    }

    /// Один ограниченный проход: истечение сроков, затем выдача по сохранённой потребности.
    pub async fn run_once(&self, now: DateTime<Utc>) -> Result<RunReport, sqlx::Error> {
        self.run_pass(now, false).await
    }

    async fn run_pass(
        &self,
        now: DateTime<Utc>,
        live_clock: bool,
    ) -> Result<RunReport, sqlx::Error> {
        let mut report = RunReport::default();
        self.expire_due_attempts(now, &mut report).await?;
        if self.config.candidate_limit <= 0 {
            return Ok(report);
        }
        let mut cursor: Option<(Uuid, String)> = None;
        loop {
            let page = {
                let mut conn = self.pool.acquire().await?;
                poll_scan_page_in_tx(&mut conn, now, cursor.clone(), self.config.candidate_limit)
                    .await?
            };
            let Some(last) = page.last() else {
                break;
            };
            cursor = Some((last.owner_id, last.account.clone()));
            for candidate in page {
                if self.service_pace_until(now).await?.is_some() {
                    return Ok(report);
                }
                match self.dispatch_candidate(&candidate, now, live_clock).await? {
                    Some((started, permit)) => {
                        permit.send(ControlDown {
                            msg: Some(control_down::Msg::GoUsagePoll(started.to_wire())),
                        });
                        report.dispatched += 1;
                    }
                    None => report.skipped += 1,
                }
            }
        }
        Ok(report)
    }

    async fn expire_due_attempts(
        &self,
        now: DateTime<Utc>,
        report: &mut RunReport,
    ) -> Result<(), sqlx::Error> {
        let mut cursor: Option<(Uuid, String)> = None;
        loop {
            let page: Vec<ExpiredPollCandidate> = {
                let mut conn = self.pool.acquire().await?;
                super::state::expired_poll_page_in_tx(
                    &mut conn,
                    now,
                    cursor.clone(),
                    self.config.candidate_limit.max(1),
                )
                .await?
            };
            let Some(last) = page.last() else {
                break;
            };
            cursor = Some((last.owner_id, last.account.clone()));
            for candidate in page {
                let mut tx = crate::db::begin(&self.pool).await?;
                let previous =
                    load_poll_state_in_tx(&mut tx, candidate.owner_id, &candidate.account).await?;
                let delay = failure_delay(
                    &self.limits,
                    previous.as_ref().map_or(1, |state| state.latest_attempt),
                    previous
                        .as_ref()
                        .and_then(|state| state.last_success_attempt),
                )
                .max(configured_floor(&self.limits));
                let next_due_at = add_delay(now, delay);
                let expired = expire_poll_attempt_in_tx(
                    &mut tx,
                    candidate.owner_id,
                    &candidate.account,
                    now,
                    next_due_at,
                )
                .await?;
                match expired {
                    Some(_) => {
                        tx.commit().await?;
                        report.expired += 1;
                    }
                    None => tx.rollback().await?,
                }
            }
        }
        Ok(())
    }

    async fn dispatch_candidate(
        &self,
        candidate: &PollScanCandidate,
        now: DateTime<Utc>,
        live_clock: bool,
    ) -> Result<Option<(StartedPoll, mpsc::OwnedPermit<ControlDown>)>, sqlx::Error> {
        let Some(machine_id) = candidate.source_machine_id else {
            return Ok(None);
        };
        if self
            .registry
            .go_usage_poll_channel(machine_id, CAPABILITY_GO_USAGE_POLL_V1)
            .is_none()
        {
            return Ok(None);
        }
        let mut tx = crate::db::begin(&self.pool).await?;
        let outcome = self
            .dispatch_locked(&mut tx, candidate, machine_id, now, live_clock)
            .await;
        let (started, permit) = match outcome {
            Ok(Some(value)) => value,
            Ok(None) => {
                tx.rollback().await?;
                return Ok(None);
            }
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error);
            }
        };
        // Сообщение уходит только после COMMIT: падение между фиксацией и отправкой
        // оставит активную попытку, которую снимет переподключение или срок ответа.
        tx.commit().await?;
        Ok(Some((started, permit)))
    }

    async fn dispatch_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        candidate: &PollScanCandidate,
        machine_id: Uuid,
        now: DateTime<Utc>,
        live_clock: bool,
    ) -> Result<Option<(StartedPoll, mpsc::OwnedPermit<ControlDown>)>, sqlx::Error> {
        // Машина запирается первой и до неё не берутся пары/состояние: допуск нового
        // потока идёт в том же порядке и не может оставить старую выдачу после инвалидации.
        let machine_exists: Option<Uuid> =
            sqlx::query_scalar("select id from machines where id=$1 for no key update")
                .bind(machine_id)
                .fetch_optional(&mut **tx)
                .await?;
        if machine_exists.is_none() {
            return Ok(None);
        }
        let Some((sender, connection_id)) = self
            .registry
            .go_usage_poll_channel(machine_id, CAPABILITY_GO_USAGE_POLL_V1)
        else {
            return Ok(None);
        };
        if candidate.named {
            super::legacy_drain::lock_owner_in_tx(tx, candidate.owner_id).await?;
        }
        lock_poll_pair_in_tx(tx, candidate.owner_id, &candidate.account).await?;
        if !super::legacy_drain::cutover_ready_in_tx(tx, &self.registry, candidate).await? {
            return Ok(None);
        }

        let now = if live_clock {
            sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(&mut **tx)
                .await?
        } else {
            now
        };
        let timeout = chrono::Duration::from_std(self.config.reply_timeout)
            .unwrap_or_else(|_| chrono::Duration::seconds(30));
        let reply_deadline = now
            .checked_add_signed(timeout)
            .filter(|deadline| *deadline > now)
            .unwrap_or_else(|| now + chrono::Duration::seconds(1));
        let request = PollStartRequest {
            owner_id: candidate.owner_id,
            account: candidate.account.clone(),
            connection: AuthenticatedConnection {
                machine_id,
                connection_id,
            },
            restore_generation: self.restore_generation,
            reply_deadline,
        };
        let started = match start_scheduled_poll_in_tx(
            tx,
            &request,
            now,
            configured_floor(&self.limits),
            candidate,
        )
        .await
        {
            Ok(PollStart::Started(started)) => started,
            Ok(_) => return Ok(None),
            Err(sqlx::Error::InvalidArgument(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        // Пока ждали строку пары, соединение могло отвалиться; замена потока
        // сериализована строкой машины, а обрыв проверяем по реестру ещё раз.
        if self
            .registry
            .go_usage_poll_channel(machine_id, CAPABILITY_GO_USAGE_POLL_V1)
            .map(|(_, current)| current)
            != Some(connection_id)
        {
            return Ok(None);
        }
        // Бронируем место в очереди до COMMIT, но само сообщение отправляем после него.
        let permit = match sender.try_reserve_owned() {
            Ok(permit) => permit,
            Err(_) => return Ok(None),
        };
        if candidate.named {
            super::legacy_drain::close_unsuppressible_admission_in_tx(tx, candidate.owner_id)
                .await?;
        }
        Ok(Some((started, permit)))
    }

    async fn service_pace_until(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        global_service_pace_until(&self.pool, &self.limits, &self.config, now).await
    }

    /// Фоновый цикл до остановки хаба.
    pub async fn run(self, stopped: watch::Receiver<bool>) {
        if *stopped.borrow() {
            return;
        }
        // Курсор уведомлений и стартовая инвалидация живут до остановки хаба.
        let state =
            tokio::sync::Mutex::new((subscribe_poll_demand(), self.config.startup_invalidate));
        crate::singleton::local(&self.pool, "go_usage_poll", stopped.clone(), |_| async {
            let mut stopped = stopped.clone();
            let (demand, invalidate) = &mut *state.lock().await;
            let mut tick = tokio::time::interval(self.config.tick);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            if std::mem::take(invalidate)
                && let Err(error) = self.startup_invalidate(Utc::now()).await
            {
                tracing::warn!(
                    kind = "go_usage_scheduler_database",
                    error = %crate::dberr::describe(&error),
                    "go usage startup invalidation failed"
                );
            }
            if *stopped.borrow() {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    changed = stopped.changed() => {
                        if changed.is_err() || *stopped.borrow() {
                            return;
                        }
                    }
                    _ = demand.changed() => {}
                    _ = tick.tick() => {}
                }
                if *stopped.borrow() {
                    return;
                }
                if let Err(error) = self.run_pass(Utc::now(), true).await {
                    tracing::warn!(
                        kind = "go_usage_scheduler_database",
                        error = %crate::dberr::describe(&error),
                        "go usage scheduler pass failed"
                    );
                }
                #[cfg(test)]
                crate::background::tests::checkpoint("poll_pass");
            }
        })
        .await;
    }
}

fn add_delay(at: DateTime<Utc>, delay: Duration) -> DateTime<Utc> {
    let delay =
        chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(300));
    at.checked_add_signed(delay)
        .unwrap_or_else(|| at + chrono::Duration::seconds(300))
}

fn failure_delay(limits: &LimitsConfig, attempt: u64, last_success: Option<u64>) -> Duration {
    let failures = attempt.saturating_sub(last_success.unwrap_or(0)).max(1);
    let index = usize::try_from(failures.saturating_sub(1)).unwrap_or(usize::MAX);
    crate::crunch::verify_delay(limits, i32::try_from(index).unwrap_or(i32::MAX))
}

/// Минимальный интервал между запросами провайдера из существующей конфигурации.
pub fn configured_floor(limits: &LimitsConfig) -> Duration {
    limits
        .poll_floor
        .get("opencode")
        .copied()
        .unwrap_or(limits.poll_min_interval)
}

/// Периодический срок после успеха: целевые четыре минуты, но не чаще
/// настроенного пола и заранее при меньшем `stale_after`. Пол по умолчанию
/// (5 минут) важнее цели 4 минуты и не меняется молча.
pub fn periodic_interval(config: &GoUsageSchedulerConfig, limits: &LimitsConfig) -> Duration {
    let target = config.periodic_target;
    let stale = limits.stale_after;
    let target = if stale.is_zero() {
        target
    } else {
        let ahead = stale / 2;
        let chosen = target.min(ahead);
        if chosen.is_zero() { target } else { chosen }
    };
    configured_floor(limits).max(target)
}

fn bounded_jitter(limit: Duration, seed: &[u8]) -> Duration {
    if limit.is_zero() {
        return Duration::ZERO;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in seed {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let max = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    let millis = if max == u64::MAX {
        hash
    } else {
        hash % (max.saturating_add(1))
    };
    Duration::from_millis(millis)
}

fn jitter_seed(machine_id: Uuid, account: &str, attempt: u64) -> Vec<u8> {
    let mut seed = Vec::with_capacity(16 + account.len() + 8);
    seed.extend_from_slice(machine_id.as_bytes());
    seed.extend_from_slice(account.as_bytes());
    seed.extend_from_slice(&attempt.to_le_bytes());
    seed
}

fn service_failure(result: &GoUsagePollResult) -> bool {
    result.failure.as_ref().is_some_and(|failure| {
        matches!(
            GoUsagePollFailureCode::try_from(failure.code),
            Ok(GoUsagePollFailureCode::RateLimited | GoUsagePollFailureCode::ServerError)
        )
    })
}

async fn global_service_pace_until(
    pool: &PgPool,
    limits: &LimitsConfig,
    config: &GoUsageSchedulerConfig,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let cutoff = now - chrono::Duration::seconds(SERVICE_FAILURE_PACE_WINDOW_SECS);
    let (count, latest): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "select count(*), max(last_failure_at) from go_usage_poll_state
          where provider='opencode'
            and last_failure_code in ('wire_rate_limited','wire_server_error')
            and last_failure_at is not null
            and last_failure_at > $1",
    )
    .bind(cutoff)
    .fetch_one(pool)
    .await?;
    let Some(latest) = latest else {
        return Ok(None);
    };
    if count == 0 {
        return Ok(None);
    }
    let index = i32::try_from(count.saturating_sub(1)).unwrap_or(i32::MAX);
    let delay = crate::crunch::verify_delay(limits, index);
    let base = add_delay(latest, delay);
    let mut seed = Vec::with_capacity(16);
    seed.extend_from_slice(&latest.timestamp_millis().to_le_bytes());
    seed.extend_from_slice(&count.to_le_bytes());
    let jitter = bounded_jitter(config.failure_jitter, &seed);
    let until = add_delay(base, jitter);
    Ok((until > now).then_some(until))
}

/// Записать коррелированный ответ с управляющего потока. Машина здесь не запирается:
/// параллельные пары A и B не ждут друг друга, а замена соединения и приём ответа
/// сериализуются на строке пары; ответ старого соединения отбрасывается проверкой
/// реестра до входа в транзакцию и отсутствием активной попытки после инвалидации.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_transport_reply(
    pool: &PgPool,
    registry: &Registry,
    limits: &LimitsConfig,
    restore_generation: Uuid,
    config: &GoUsageSchedulerConfig,
    machine_id: Uuid,
    connection_id: Uuid,
    received_at: DateTime<Utc>,
    result: &GoUsagePollResult,
) -> Result<(), sqlx::Error> {
    if !registry.go_usage_poll_current(machine_id, connection_id, CAPABILITY_GO_USAGE_POLL_V1) {
        return Ok(());
    }
    if !canterlot_proto::limits::valid_account(&result.account) {
        return Ok(());
    }
    let mut tx = crate::db::begin(pool).await?;
    let owner_id: Option<Uuid> = sqlx::query_scalar("select owner_id from machines where id=$1")
        .bind(machine_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(owner_id) = owner_id else {
        tx.rollback().await?;
        return Ok(());
    };
    let previous = load_poll_state_in_tx(&mut tx, owner_id, &result.account).await?;
    let Some(previous) = previous else {
        tx.rollback().await?;
        return Ok(());
    };
    let valid_success =
        result.failure.is_none() && result.success.is_some() && valid_go_usage_poll_result(result);
    let floor = configured_floor(limits);
    let delay = if valid_success {
        periodic_interval(config, limits)
    } else {
        let service = service_failure(result);
        let retry_after = result
            .failure
            .as_ref()
            .and_then(|failure| failure.retry_after_seconds)
            .filter(|_| service)
            .map(|seconds| Duration::from_secs(u64::from(seconds)))
            .unwrap_or(Duration::ZERO);
        let base = failure_delay(limits, result.attempt, previous.last_success_attempt)
            .max(floor)
            .max(retry_after);
        let jitter = if service {
            bounded_jitter(
                config.failure_jitter,
                &jitter_seed(machine_id, &result.account, result.attempt),
            )
        } else {
            Duration::ZERO
        };
        base.saturating_add(jitter)
    };
    let trust = PollReplyTrust {
        owner_id,
        connection: AuthenticatedConnection {
            machine_id,
            connection_id,
        },
        restore_generation,
        hub_received_at: received_at,
        next_due_at: add_delay(received_at, delay),
    };
    let outcome = record_reply_checked_with_limits_in_tx(
        &mut tx,
        trust,
        result,
        limits,
        Uuid::now_v7(),
        || registry.go_usage_poll_current(machine_id, connection_id, CAPABILITY_GO_USAGE_POLL_V1),
    )
    .await?;
    let published = matches!(outcome, RecordedPollReply::Published { .. });
    match outcome {
        RecordedPollReply::Ignored(_) => tx.rollback().await?,
        RecordedPollReply::Failed { .. } | RecordedPollReply::Published { .. } => {
            tx.commit().await?;
        }
    }
    if published {
        crate::scheduler::notify_pool(pool);
    }
    Ok(())
}

fn demand_generation() -> &'static watch::Sender<u64> {
    static GENERATION: std::sync::OnceLock<watch::Sender<u64>> = std::sync::OnceLock::new();
    GENERATION.get_or_init(|| watch::channel(0).0)
}

/// Разбудить фоновый цикл после COMMIT сохранённой потребности. Синхронно и без
/// аргументов: вызывающий не держит замков, а потерянный сигнал закроет плановый скан.
pub(crate) fn notify_poll_demand() {
    demand_generation().send_modify(|value| *value = value.wrapping_add(1));
}

pub(crate) fn subscribe_poll_demand() -> watch::Receiver<u64> {
    demand_generation().subscribe()
}

#[cfg(test)]
mod tests;
