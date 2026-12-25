//! Чистый допуск одного ответа именованного опроса OpenCode Go по доверенному
//! контексту попытки. Модуль не читает базу, не блокирует пары и не заводит
//! второй системы квоты: он только классифицирует ответ как отброшенный,
//! коррелированный типизированный отказ или снимок, готовый к атомарной записи.
//! Прежний успешный снимок, политика свежести и границы завершений остаются
//! за транзакцией вызывающего.

use std::fmt;

use canterlot_proto::limits::valid_go_usage_poll_result;
use canterlot_proto::worker::v1::{
    GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollWindow, GoUsageWindowStatus,
};
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use crate::quota_identity::QuotaPair;

pub(crate) mod legacy_drain;
mod scheduler;
mod state;
pub use scheduler::{
    GO_USAGE_AUTO_TARGET, GoUsageBackground, GoUsageScheduler, GoUsageSchedulerConfig,
    MAX_GO_USAGE_POLL_RESERVATIONS, RunReport,
};
pub(crate) use scheduler::{configured_floor, notify_poll_demand, record_transport_reply};
pub use state::*;

/// Допуск расхождения часов воркера и хаба.
pub const GO_POLL_CLOCK_SKEW_SECS: i64 = 5 * 60;
/// Длительность пятичасового окна.
pub const GO_ROLLING_WINDOW_SECS: i64 = 5 * 60 * 60;
/// Длительность недельного окна.
pub const GO_WEEKLY_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;
/// Верхняя граница месячного окна.
pub const GO_MONTHLY_WINDOW_SECS: i64 = 31 * 24 * 60 * 60;

/// Точная неизменяемая привязка выданной попытки опроса. Пустая учётная запись
/// не означает владельца, а UUID приходят только каноническими ненулевыми.
#[derive(Clone, PartialEq, Eq)]
pub struct PinnedPollRequest {
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub attempt: u64,
    pub restore_generation: Uuid,
    pub connection_id: Uuid,
}

impl fmt::Debug for PinnedPollRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedPollRequest")
            .field("account_bytes", &self.account.len())
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// Доверенный текущий источник пары: владелец, сама пара, назначенная машина и
/// выбранные профиль с ревизией. Харнесс здесь не участвует, поэтому Pi-only пара
/// не требует фиктивного OpenCode.
#[derive(Clone, PartialEq, Eq)]
pub struct TrustedSource {
    pub owner_id: Uuid,
    pub pair: QuotaPair,
    pub machine_id: Uuid,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
}

impl fmt::Debug for TrustedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustedSource").finish_non_exhaustive()
    }
}

/// Личность уже прошедшего проверку управляющего соединения.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AuthenticatedConnection {
    pub machine_id: Uuid,
    pub connection_id: Uuid,
}

impl fmt::Debug for AuthenticatedConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticatedConnection")
            .finish_non_exhaustive()
    }
}

/// Единственная незавершённая попытка опроса со своим неизменяемым запросом,
/// временем начала по часам хаба, сроком ответа и границей завершений на старте.
#[derive(Clone, PartialEq, Eq)]
pub struct OutstandingAttempt {
    pub request: PinnedPollRequest,
    pub hub_started_at: DateTime<Utc>,
    pub reply_deadline: DateTime<Utc>,
    pub completion_boundary: i64,
}

impl fmt::Debug for OutstandingAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutstandingAttempt")
            .field("request", &self.request)
            .field("hub_started_at", &self.hub_started_at)
            .field("reply_deadline", &self.reply_deadline)
            .field("completion_boundary", &self.completion_boundary)
            .finish()
    }
}

/// Доверенный контекст приёма одного ответа: текущий источник пары, авторизованное
/// соединение, поколение восстановления, последняя и ожидающая попытки, а также
/// фактические часы хаба в момент получения ответа.
#[derive(Clone, PartialEq, Eq)]
pub struct TrustedPollContext {
    pub source: TrustedSource,
    pub connection: AuthenticatedConnection,
    pub restore_generation: Uuid,
    pub latest_attempt: u64,
    pub outstanding: Option<OutstandingAttempt>,
    pub hub_received_at: DateTime<Utc>,
}

impl fmt::Debug for TrustedPollContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustedPollContext")
            .field("latest_attempt", &self.latest_attempt)
            .field("has_outstanding", &self.outstanding.is_some())
            .field("hub_received_at", &self.hub_received_at)
            .finish_non_exhaustive()
    }
}

/// Статус окна из ответа провайдера как явный факт, а не выведенный из процента.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowStatus {
    Ok,
    RateLimited,
}

/// Одно окно цельного снимка: статус, присутствующий процент 0..=100 и полный срок
/// сброса с сохранением долей секунды.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub status: WindowStatus,
    pub percent: u8,
    pub resets_at: DateTime<Utc>,
}

/// Снимок одной успешной попытки, пригодный для атомарной записи. Времена хаба и
/// воркера разделены; выдуманной метки провайдера нет (`provider_as_of = None`).
#[derive(Clone, PartialEq, Eq)]
pub struct PublishedSnapshot {
    pub owner_id: Uuid,
    pub pair: QuotaPair,
    pub machine_id: Uuid,
    pub connection_id: Uuid,
    pub restore_generation: Uuid,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub attempt: u64,
    pub hub_started_at: DateTime<Utc>,
    pub worker_fetched_at: DateTime<Utc>,
    pub hub_received_at: DateTime<Utc>,
    pub completion_boundary: i64,
    pub provider_as_of: Option<DateTime<Utc>>,
    pub rolling: WindowSnapshot,
    pub weekly: WindowSnapshot,
    pub monthly: WindowSnapshot,
}

impl fmt::Debug for PublishedSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublishedSnapshot")
            .field("attempt", &self.attempt)
            .field("hub_started_at", &self.hub_started_at)
            .field("worker_fetched_at", &self.worker_fetched_at)
            .field("hub_received_at", &self.hub_received_at)
            .field("completion_boundary", &self.completion_boundary)
            .field("provider_as_of", &self.provider_as_of)
            .field("rolling", &self.rolling)
            .field("weekly", &self.weekly)
            .field("monthly", &self.monthly)
            .finish_non_exhaustive()
    }
}

/// Почему ответ отброшен без обновления снимка и без расхода новой попытки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoreReason {
    Absent,
    AlreadySettled,
    OldAttempt,
    Mismatched,
    WrongContext,
}

impl fmt::Display for IgnoreReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Absent => "no outstanding go poll attempt",
            Self::AlreadySettled => "go poll attempt already settled",
            Self::OldAttempt => "stale go poll attempt",
            Self::Mismatched => "go poll correlation mismatch",
            Self::WrongContext => "go poll context mismatch",
        })
    }
}

/// Типизированная причина отказа текущей попытки. Ни один вариант не означает
/// исчерпание квоты подписки и не стирает последний успешный снимок.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollFailure {
    Wire {
        code: GoUsagePollFailureCode,
        retry_after_seconds: Option<u32>,
    },
    ReplyTimeout,
    InvalidTiming,
    InvalidResult,
    FetchedBeforePollStart,
    FetchedAfterHubReceipt,
    ResetNotFuture,
    ResetExpiredAtReceipt,
    ResetHorizonTooFar,
    ConnectionReplaced,
    SourceChanged,
}

impl fmt::Display for PollFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Wire { .. } => "go usage wire failure",
            Self::ReplyTimeout => "go usage reply timeout",
            Self::InvalidTiming => "go usage invalid timing",
            Self::InvalidResult => "go usage invalid result",
            Self::FetchedBeforePollStart => "go usage fetch before poll start",
            Self::FetchedAfterHubReceipt => "go usage fetch after hub receipt",
            Self::ResetNotFuture => "go usage reset not future",
            Self::ResetExpiredAtReceipt => "go usage reset expired at receipt",
            Self::ResetHorizonTooFar => "go usage reset horizon too far",
            Self::ConnectionReplaced => "go usage connection replaced",
            Self::SourceChanged => "go usage source changed",
        })
    }
}

/// Коррелированный отказ текущей попытки с номером попытки без снимка.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedPoll {
    pub attempt: u64,
    pub failure: PollFailure,
}

/// Итог допуска одного ответа. Только `Published` несёт три окна для атомарной
/// записи; `Failed` сохраняет прежний успех и отдельный типизированный сбой.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    Ignored(IgnoreReason),
    Failed(FailedPoll),
    Published(Box<PublishedSnapshot>),
}

/// Классификация одного ответа по доверенному контексту. Ответы с чужой
/// корреляцией отбрасываются без записи; коррелированный отказ или повреждённый
/// снимок дают типизированный отказ; только цельный успех готов к публикации.
pub fn admit_reply(context: &TrustedPollContext, reply: &GoUsagePollResult) -> Admission {
    let Some(outstanding) = &context.outstanding else {
        if context.latest_attempt == 0 {
            return Admission::Ignored(IgnoreReason::Absent);
        }
        return if reply.attempt < context.latest_attempt {
            Admission::Ignored(IgnoreReason::OldAttempt)
        } else if reply.attempt == context.latest_attempt {
            Admission::Ignored(IgnoreReason::AlreadySettled)
        } else {
            Admission::Ignored(IgnoreReason::Absent)
        };
    };
    let pin = &outstanding.request;
    if reply.attempt < pin.attempt {
        return Admission::Ignored(IgnoreReason::OldAttempt);
    }
    if reply.attempt > pin.attempt {
        return Admission::Ignored(IgnoreReason::Mismatched);
    }
    if reply.account != pin.account
        || reply.profile_id != pin.profile_id.to_string()
        || reply.binding_revision != pin.binding_revision.to_string()
        || reply.attempt != pin.attempt
        || reply.restore_generation != pin.restore_generation.to_string()
        || reply.connection_id != pin.connection_id.to_string()
    {
        return Admission::Ignored(IgnoreReason::Mismatched);
    }
    if context.latest_attempt != pin.attempt
        || pin.attempt == 0
        || context.source.owner_id.is_nil()
        || context.source.machine_id.is_nil()
        || context.source.profile_id.is_nil()
        || context.source.binding_revision.is_nil()
        || context.source.profile_id != pin.profile_id
        || context.source.binding_revision != pin.binding_revision
        || context.source.machine_id != context.connection.machine_id
        || context.connection.machine_id.is_nil()
        || context.connection.connection_id.is_nil()
        || context.connection.connection_id != pin.connection_id
        || context.restore_generation.is_nil()
        || context.restore_generation != pin.restore_generation
        || pin.profile_id.is_nil()
        || pin.binding_revision.is_nil()
        || pin.restore_generation.is_nil()
        || pin.connection_id.is_nil()
        || context.source.pair.account != pin.account
        || context.source.pair.subscription != "opencode"
        || context.source.pair.validate().is_err()
    {
        return Admission::Ignored(IgnoreReason::WrongContext);
    }
    let attempt = pin.attempt;
    let failed = |failure| Admission::Failed(FailedPoll { attempt, failure });
    if outstanding.reply_deadline < outstanding.hub_started_at
        || context.hub_received_at < outstanding.hub_started_at
    {
        return failed(PollFailure::InvalidTiming);
    }
    if context.hub_received_at > outstanding.reply_deadline {
        return failed(PollFailure::ReplyTimeout);
    }
    if !valid_go_usage_poll_result(reply) {
        return failed(PollFailure::InvalidResult);
    }
    if let Some(failure) = &reply.failure {
        let Ok(code) = GoUsagePollFailureCode::try_from(failure.code) else {
            return failed(PollFailure::InvalidResult);
        };
        return failed(PollFailure::Wire {
            code,
            retry_after_seconds: failure.retry_after_seconds,
        });
    }
    let Some(success) = &reply.success else {
        return failed(PollFailure::InvalidResult);
    };
    let Some(fetched_at) = i64::try_from(success.fetched_at_ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
    else {
        return failed(PollFailure::InvalidResult);
    };
    let skew = Duration::seconds(GO_POLL_CLOCK_SKEW_SECS);
    let Some(earliest_fetch) = outstanding.hub_started_at.checked_sub_signed(skew) else {
        return failed(PollFailure::InvalidTiming);
    };
    if fetched_at < earliest_fetch {
        return failed(PollFailure::FetchedBeforePollStart);
    }
    let Some(latest_fetch) = context.hub_received_at.checked_add_signed(skew) else {
        return failed(PollFailure::InvalidTiming);
    };
    if fetched_at > latest_fetch {
        return failed(PollFailure::FetchedAfterHubReceipt);
    }
    let Some(rolling) = success.rolling.as_ref() else {
        return failed(PollFailure::InvalidResult);
    };
    let Some(weekly) = success.weekly.as_ref() else {
        return failed(PollFailure::InvalidResult);
    };
    let Some(monthly) = success.monthly.as_ref() else {
        return failed(PollFailure::InvalidResult);
    };
    let rolling = match convert_window(
        rolling,
        fetched_at,
        context.hub_received_at,
        GO_ROLLING_WINDOW_SECS,
    ) {
        Ok(window) => window,
        Err(reason) => return failed(reason),
    };
    let weekly = match convert_window(
        weekly,
        fetched_at,
        context.hub_received_at,
        GO_WEEKLY_WINDOW_SECS,
    ) {
        Ok(window) => window,
        Err(reason) => return failed(reason),
    };
    let monthly = match convert_window(
        monthly,
        fetched_at,
        context.hub_received_at,
        GO_MONTHLY_WINDOW_SECS,
    ) {
        Ok(window) => window,
        Err(reason) => return failed(reason),
    };
    Admission::Published(Box::new(PublishedSnapshot {
        owner_id: context.source.owner_id,
        pair: context.source.pair.clone(),
        machine_id: context.source.machine_id,
        connection_id: pin.connection_id,
        restore_generation: pin.restore_generation,
        profile_id: pin.profile_id,
        binding_revision: pin.binding_revision,
        attempt,
        hub_started_at: outstanding.hub_started_at,
        worker_fetched_at: fetched_at,
        hub_received_at: context.hub_received_at,
        completion_boundary: outstanding.completion_boundary,
        provider_as_of: None,
        rolling,
        weekly,
        monthly,
    }))
}

fn convert_window(
    window: &GoUsagePollWindow,
    fetched_at: DateTime<Utc>,
    hub_received_at: DateTime<Utc>,
    window_secs: i64,
) -> Result<WindowSnapshot, PollFailure> {
    let status = match GoUsageWindowStatus::try_from(window.status) {
        Ok(GoUsageWindowStatus::Ok) => WindowStatus::Ok,
        Ok(GoUsageWindowStatus::RateLimited) => WindowStatus::RateLimited,
        _ => return Err(PollFailure::InvalidResult),
    };
    let percent = window
        .percent
        .and_then(|percent| u8::try_from(percent).ok())
        .ok_or(PollFailure::InvalidResult)?;
    let resets_at = i64::try_from(window.resets_at_seconds)
        .ok()
        .and_then(|seconds| DateTime::from_timestamp(seconds, window.resets_at_nanos))
        .ok_or(PollFailure::InvalidResult)?;
    if resets_at <= fetched_at {
        return Err(PollFailure::ResetNotFuture);
    }
    if resets_at <= hub_received_at {
        return Err(PollFailure::ResetExpiredAtReceipt);
    }
    let horizon = fetched_at
        .checked_add_signed(Duration::seconds(window_secs + GO_POLL_CLOCK_SKEW_SECS))
        .ok_or(PollFailure::InvalidResult)?;
    if resets_at > horizon {
        return Err(PollFailure::ResetHorizonTooFar);
    }
    Ok(WindowSnapshot {
        status,
        percent,
        resets_at,
    })
}

#[cfg(test)]
mod tests;
