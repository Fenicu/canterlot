//! Долговечное состояние прямого опроса OpenCode Go и его атомарная публикация.
//!
//! Все функции работают в транзакции вызывающего. Порядок замков: строка пары
//! (`provider_limits`) и per-pair advisory, затем строка состояния опроса. Чтение
//! кандидатов не запирает строку опроса; планировщик после чтения берёт замок пары
//! и только затем перечитывает состояние. Сетевых вызовов и пробуждения в памяти
//! здесь нет: вызывающий коммитит начало попытки до отправки и будит цикл после
//! COMMIT; сохранённая потребность служит запасным сканом.

use std::time::Duration as StdDuration;

use canterlot_proto::limits::valid_account;
use canterlot_proto::worker::v1::{GoUsagePoll, GoUsagePollFailureCode, GoUsagePollResult};
use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    Admission, AuthenticatedConnection, FailedPoll, IgnoreReason, OutstandingAttempt,
    PinnedPollRequest, PollFailure, PublishedSnapshot, TrustedPollContext, TrustedSource,
    WindowStatus, admit_reply,
};
use crate::quota_identity::QuotaPair;

const PROVIDER: &str = "opencode";

/// Текущий выбранный источник пары: машина, профиль и ревизия привязки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollSource {
    pub machine_id: Uuid,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
}

/// Запрос начала одной попытки. Cutoff завершений не передаётся: он берётся из
/// живого `completion_seq` пары под замком в момент начала попытки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollStartRequest {
    pub owner_id: Uuid,
    pub account: String,
    pub connection: AuthenticatedConnection,
    pub restore_generation: Uuid,
    pub reply_deadline: DateTime<Utc>,
}

/// Начатая попытка с точной неизменяемой привязкой для отправки после COMMIT.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedPoll {
    pub request: PinnedPollRequest,
    pub source_machine_id: Uuid,
    pub hub_started_at: DateTime<Utc>,
    pub reply_deadline: DateTime<Utc>,
    pub completion_boundary: i64,
}

impl StartedPoll {
    /// Точное сообщение провода для этой попытки; парсер ввода не дублируется.
    pub fn to_wire(&self) -> GoUsagePoll {
        GoUsagePoll {
            account: self.request.account.clone(),
            profile_id: self.request.profile_id.to_string(),
            binding_revision: self.request.binding_revision.to_string(),
            attempt: self.request.attempt,
            restore_generation: self.request.restore_generation.to_string(),
            connection_id: self.request.connection_id.to_string(),
        }
    }
}

/// Исход попытки начать опрос. Активная попытка и не наступивший срок не двигают
/// номер попытки и не меняют её привязку.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollStart {
    Started(StartedPoll),
    Active { attempt: u64 },
    Busy,
    NotDue,
    SourceMissing,
}

/// Итог записи сохранённой потребности в опросе.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollDemand {
    pub pending_refresh: bool,
    pub active_attempt: Option<u64>,
    pub next_due_at: Option<DateTime<Utc>>,
}

/// Итог продвижения последовательности завершений и сохранения потребности.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionAdvance {
    pub completion_seq: i64,
    pub pending_refresh: bool,
    pub active_attempt: Option<u64>,
}

/// Изменение выбранного источника пары.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceUpdate {
    pub changed: bool,
    pub invalidated_attempt: Option<u64>,
}

/// Инвалидированная попытка при замене соединения машины.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidatedPoll {
    pub owner_id: Uuid,
    pub account: String,
    pub attempt: u64,
}

/// Истёкшая по сроку попытка с отдельным сроком следующего опроса.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpiredPoll {
    pub attempt: u64,
    pub next_due_at: DateTime<Utc>,
}

/// Доверенные данные принятого ответа: владелец, авторизованное соединение,
/// поколение восстановления, момент получения по часам хаба и срок следующего
/// планового опроса (его может отодвинуть Retry-After).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollReplyTrust {
    pub owner_id: Uuid,
    pub connection: AuthenticatedConnection,
    pub restore_generation: Uuid,
    pub hub_received_at: DateTime<Utc>,
    pub next_due_at: DateTime<Utc>,
}

/// Итог приёма одного ответа с состоянием попытки после классификации.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedPollReply {
    Ignored(IgnoreReason),
    Failed {
        attempt: u64,
        failure: PollFailure,
        next_due_at: DateTime<Utc>,
    },
    Published {
        snapshot: Box<PublishedSnapshot>,
        next_due_at: DateTime<Utc>,
    },
}

/// Кандидат на плановый опрос из чтения без блокировок.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollCandidate {
    pub owner_id: Uuid,
    pub account: String,
}

/// Кандидат страницы планировщика с машиной выбранного источника; `None` значит,
/// что источник ещё не назначен и строку нужно пропустить без отмены потребности.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct PollScanCandidate {
    pub owner_id: Uuid,
    pub account: String,
    pub source_machine_id: Option<Uuid>,
    pub(crate) activation_epoch: Option<Uuid>,
    pub(crate) named: bool,
}

/// Кандидат на явное истечение срока активной попытки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpiredPollCandidate {
    pub owner_id: Uuid,
    pub account: String,
}

/// Сохранённая активная попытка с машиной, временем старта и cutoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredAttempt {
    pub request: PinnedPollRequest,
    pub machine_id: Uuid,
    pub hub_started_at: DateTime<Utc>,
    pub reply_deadline: DateTime<Utc>,
    pub completion_boundary: i64,
}

/// Сохранённый типизированный отказ текущей пары; не стирает последний успех.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFailure {
    pub attempt: u64,
    pub code: String,
    pub retry_after_seconds: Option<u32>,
    pub at: DateTime<Utc>,
}

/// Наблюдаемое состояние пары опроса для последующих решений и тестов.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollState {
    pub owner_id: Uuid,
    pub provider: String,
    pub account: String,
    pub source: Option<PollSource>,
    last_selected_profile_id: Option<Uuid>,
    pub completion_seq: i64,
    pub latest_attempt: u64,
    pub outstanding: Option<StoredAttempt>,
    pub pending_refresh: bool,
    pub next_due_at: Option<DateTime<Utc>>,
    pub covered_completion_seq: i64,
    pub last_success_attempt: Option<u64>,
    pub last_success_fetched_at: Option<DateTime<Utc>>,
    pub last_success_received_at: Option<DateTime<Utc>>,
    pub last_failure: Option<StoredFailure>,
    pub hard_failure_code: Option<String>,
}

#[derive(sqlx::FromRow)]
struct StateRow {
    owner_id: Uuid,
    provider: String,
    account: String,
    source_machine_id: Option<Uuid>,
    source_profile_id: Option<Uuid>,
    source_binding_revision: Option<Uuid>,
    // Некоторые тесты запускают обработчики на схеме до миграции 0226.
    #[cfg_attr(test, sqlx(default))]
    last_selected_profile_id: Option<Uuid>,
    completion_seq: i64,
    latest_attempt: i64,
    outstanding_attempt: Option<i64>,
    attempt_machine_id: Option<Uuid>,
    attempt_profile_id: Option<Uuid>,
    attempt_binding_revision: Option<Uuid>,
    attempt_connection_id: Option<Uuid>,
    attempt_restore_generation: Option<Uuid>,
    attempt_started_at: Option<DateTime<Utc>>,
    attempt_reply_deadline: Option<DateTime<Utc>>,
    attempt_cutoff: Option<i64>,
    pending_refresh: bool,
    next_due_at: Option<DateTime<Utc>>,
    covered_completion_seq: i64,
    last_success_attempt: Option<i64>,
    last_success_fetched_at: Option<DateTime<Utc>>,
    last_success_received_at: Option<DateTime<Utc>>,
    last_failure_at: Option<DateTime<Utc>>,
    last_failure_attempt: Option<i64>,
    last_failure_code: Option<String>,
    last_failure_retry_after_seconds: Option<i32>,
    hard_failure_code: Option<String>,
}

#[derive(sqlx::FromRow)]
struct SnapshotRow {
    owner_id: Uuid,
    account: String,
    source_machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    profile_id: Uuid,
    binding_revision: Uuid,
    attempt: i64,
    hub_started_at: DateTime<Utc>,
    worker_fetched_at: DateTime<Utc>,
    hub_received_at: DateTime<Utc>,
    completion_boundary: i64,
    provider_as_of: Option<DateTime<Utc>>,
    rolling_status: String,
    rolling_percent: i32,
    rolling_resets_at: DateTime<Utc>,
    weekly_status: String,
    weekly_percent: i32,
    weekly_resets_at: DateTime<Utc>,
    monthly_status: String,
    monthly_percent: i32,
    monthly_resets_at: DateTime<Utc>,
}

fn invalid(message: &'static str) -> sqlx::Error {
    sqlx::Error::Protocol(message.to_owned())
}

fn validate_key(owner_id: Uuid, account: &str) -> Result<(), sqlx::Error> {
    if owner_id.is_nil() || !valid_account(account) {
        return Err(sqlx::Error::InvalidArgument("invalid poll pair".into()));
    }
    Ok(())
}

fn validate_source(source: PollSource) -> Result<(), sqlx::Error> {
    if source.machine_id.is_nil() || source.profile_id.is_nil() || source.binding_revision.is_nil()
    {
        return Err(sqlx::Error::InvalidArgument("invalid poll source".into()));
    }
    Ok(())
}

async fn emit_pair_invalidated_if_named_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    if crate::quota_lifecycle::is_named_pair_in_tx(&mut *conn, owner_id, PROVIDER, account).await? {
        crate::limits::emit_pair_invalidated(conn, owner_id, account, correlation_id).await?;
    }
    Ok(())
}

fn status_text(status: WindowStatus) -> &'static str {
    match status {
        WindowStatus::Ok => "ok",
        WindowStatus::RateLimited => "rate_limited",
    }
}

fn parse_status(value: &str) -> Result<WindowStatus, sqlx::Error> {
    match value {
        "ok" => Ok(WindowStatus::Ok),
        "rate_limited" => Ok(WindowStatus::RateLimited),
        _ => Err(invalid("invalid stored window status")),
    }
}

fn failure_code(failure: PollFailure) -> (&'static str, Option<u32>) {
    match failure {
        PollFailure::Wire {
            code,
            retry_after_seconds,
        } => {
            let name = match code {
                GoUsagePollFailureCode::Unavailable => "wire_unavailable",
                GoUsagePollFailureCode::Busy => "wire_busy",
                GoUsagePollFailureCode::Duplicate => "wire_duplicate",
                GoUsagePollFailureCode::AccountInvalid => "wire_account_invalid",
                GoUsagePollFailureCode::ProfileNotFound => "wire_profile_not_found",
                GoUsagePollFailureCode::RevisionStale => "wire_revision_stale",
                GoUsagePollFailureCode::SourceMissing => "wire_source_missing",
                GoUsagePollFailureCode::SourceChanged => "wire_source_changed",
                GoUsagePollFailureCode::SourceLinked => "wire_source_linked",
                GoUsagePollFailureCode::SourceOverpermissive => "wire_source_overpermissive",
                GoUsagePollFailureCode::StateInvalid => "wire_state_invalid",
                GoUsagePollFailureCode::InvalidKey => "wire_invalid_key",
                GoUsagePollFailureCode::Unauthorized => "wire_unauthorized",
                GoUsagePollFailureCode::AccessNotConfirmed => "wire_access_not_confirmed",
                GoUsagePollFailureCode::RateLimited => "wire_rate_limited",
                GoUsagePollFailureCode::Redirect => "wire_redirect",
                GoUsagePollFailureCode::ServerError => "wire_server_error",
                GoUsagePollFailureCode::Network => "wire_network",
                GoUsagePollFailureCode::Timeout => "wire_timeout",
                GoUsagePollFailureCode::ResponseTooLarge => "wire_response_too_large",
                GoUsagePollFailureCode::InvalidResponse => "wire_invalid_response",
                GoUsagePollFailureCode::UnexpectedStatus => "wire_unexpected_status",
                GoUsagePollFailureCode::Unspecified => "wire_unspecified",
            };
            (name, retry_after_seconds)
        }
        PollFailure::ReplyTimeout => ("reply_timeout", None),
        PollFailure::InvalidTiming => ("invalid_timing", None),
        PollFailure::InvalidResult => ("invalid_result", None),
        PollFailure::FetchedBeforePollStart => ("fetched_before_poll_start", None),
        PollFailure::FetchedAfterHubReceipt => ("fetched_after_hub_receipt", None),
        PollFailure::ResetNotFuture => ("reset_not_future", None),
        PollFailure::ResetExpiredAtReceipt => ("reset_expired_at_receipt", None),
        PollFailure::ResetHorizonTooFar => ("reset_horizon_too_far", None),
        PollFailure::ConnectionReplaced => ("connection_replaced", None),
        PollFailure::SourceChanged => ("source_changed", None),
    }
}

fn next_due_after_failure(
    wanted: DateTime<Utc>,
    received_at: DateTime<Utc>,
    failure: PollFailure,
) -> Result<DateTime<Utc>, sqlx::Error> {
    let base = wanted.max(received_at);
    match failure {
        PollFailure::Wire {
            retry_after_seconds: Some(seconds),
            ..
        } => {
            let retry = received_at
                .checked_add_signed(chrono::Duration::seconds(i64::from(seconds)))
                .ok_or_else(|| invalid("poll retry deadline overflow"))?;
            Ok(base.max(retry))
        }
        _ => Ok(base),
    }
}

/// Взять пару в утверждённом порядке: строка `provider_limits`, затем per-pair advisory.
pub async fn lock_poll_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<(), sqlx::Error> {
    validate_key(owner_id, account)?;
    crate::limits::lock_provider(conn, PROVIDER, account).await?;
    crate::limits::lock_limit_pair_advisory_in_tx(&mut *conn, owner_id, PROVIDER, account).await?;
    Ok(())
}

async fn ensure_state_row_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<StateRow, sqlx::Error> {
    sqlx::query(
        "insert into go_usage_poll_state(owner_id, provider, account, updated_at)
         values($1,$2,$3,$4)
         on conflict (owner_id, provider, account) do nothing",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(account)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    sqlx::query_as::<_, StateRow>(
        "select * from go_usage_poll_state
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(account)
    .fetch_one(&mut *conn)
    .await
}

/// Взять строку состояния пары после того, как вызывающий уже взял замок пары
/// (`lock_poll_pair_in_tx`), создавая её при отсутствии. Нужен предварительному
/// проходу SJ до очередей и исполнений.
pub(crate) async fn lock_or_create_poll_state_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    validate_key(owner_id, account)?;
    ensure_state_row_in_tx(&mut *conn, owner_id, account, now).await?;
    Ok(())
}

async fn fetch_state_for_update_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<Option<StateRow>, sqlx::Error> {
    sqlx::query_as::<_, StateRow>(
        "select * from go_usage_poll_state
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await
}

fn row_source(row: &StateRow) -> Result<Option<PollSource>, sqlx::Error> {
    match (
        row.source_machine_id,
        row.source_profile_id,
        row.source_binding_revision,
    ) {
        (None, None, None) => Ok(None),
        (Some(machine_id), Some(profile_id), Some(binding_revision)) => Ok(Some(PollSource {
            machine_id,
            profile_id,
            binding_revision,
        })),
        _ => Err(invalid("partial poll source row")),
    }
}

fn chrono_delay(delay: StdDuration) -> chrono::Duration {
    chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(300))
}

fn last_polled_at(row: &StateRow) -> Option<DateTime<Utc>> {
    match (row.last_success_received_at, row.last_failure_at) {
        (Some(success), Some(failure)) => Some(success.max(failure)),
        (Some(success), None) => Some(success),
        (None, Some(failure)) => Some(failure),
        (None, None) => None,
    }
}

fn mandatory_not_before(row: &StateRow, min_interval: StdDuration) -> Option<DateTime<Utc>> {
    let floor =
        last_polled_at(row).and_then(|at| at.checked_add_signed(chrono_delay(min_interval)));
    if row.last_failure_at.is_some() {
        match (row.next_due_at, floor) {
            (Some(due), Some(floor)) => Some(due.max(floor)),
            (Some(due), None) => Some(due),
            (None, Some(floor)) => Some(floor),
            (None, None) => None,
        }
    } else {
        floor
    }
}

fn effective_due_for_row(
    row: &StateRow,
    min_interval: StdDuration,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if row.outstanding_attempt.is_some() {
        return None;
    }
    let mandatory = mandatory_not_before(row, min_interval);
    Some(mandatory.map_or(now, |at| at.max(now)))
}

fn row_attempt(row: &StateRow) -> Result<Option<StoredAttempt>, sqlx::Error> {
    let Some(attempt) = row.outstanding_attempt else {
        return Ok(None);
    };
    let attempt = u64::try_from(attempt).map_err(|_| invalid("invalid poll attempt"))?;
    let Some(machine_id) = row.attempt_machine_id else {
        return Err(invalid("missing attempt machine"));
    };
    let Some(profile_id) = row.attempt_profile_id else {
        return Err(invalid("missing attempt profile"));
    };
    let Some(binding_revision) = row.attempt_binding_revision else {
        return Err(invalid("missing attempt revision"));
    };
    let Some(connection_id) = row.attempt_connection_id else {
        return Err(invalid("missing attempt connection"));
    };
    let Some(restore_generation) = row.attempt_restore_generation else {
        return Err(invalid("missing attempt restore generation"));
    };
    let Some(hub_started_at) = row.attempt_started_at else {
        return Err(invalid("missing attempt start"));
    };
    let Some(reply_deadline) = row.attempt_reply_deadline else {
        return Err(invalid("missing attempt deadline"));
    };
    let Some(completion_boundary) = row.attempt_cutoff else {
        return Err(invalid("missing attempt cutoff"));
    };
    Ok(Some(StoredAttempt {
        request: PinnedPollRequest {
            account: row.account.clone(),
            profile_id,
            binding_revision,
            attempt,
            restore_generation,
            connection_id,
        },
        machine_id,
        hub_started_at,
        reply_deadline,
        completion_boundary,
    }))
}

fn row_state(row: StateRow) -> Result<PollState, sqlx::Error> {
    let source = row_source(&row)?;
    let outstanding = row_attempt(&row)?;
    let last_success_attempt = row
        .last_success_attempt
        .map(|value| u64::try_from(value).map_err(|_| invalid("invalid success attempt")))
        .transpose()?;
    let last_failure = match (
        row.last_failure_at,
        row.last_failure_attempt,
        row.last_failure_code,
    ) {
        (None, None, None) => None,
        (Some(at), Some(attempt), Some(code)) => Some(StoredFailure {
            attempt: u64::try_from(attempt).map_err(|_| invalid("invalid failure attempt"))?,
            code,
            retry_after_seconds: row
                .last_failure_retry_after_seconds
                .and_then(|value| u32::try_from(value).ok()),
            at,
        }),
        _ => return Err(invalid("partial poll failure row")),
    };
    Ok(PollState {
        owner_id: row.owner_id,
        provider: row.provider,
        account: row.account,
        source,
        last_selected_profile_id: row.last_selected_profile_id,
        completion_seq: row.completion_seq,
        latest_attempt: u64::try_from(row.latest_attempt)
            .map_err(|_| invalid("invalid latest attempt"))?,
        outstanding,
        pending_refresh: row.pending_refresh,
        next_due_at: row.next_due_at,
        covered_completion_seq: row.covered_completion_seq,
        last_success_attempt,
        last_success_fetched_at: row.last_success_fetched_at,
        last_success_received_at: row.last_success_received_at,
        last_failure,
        hard_failure_code: row.hard_failure_code,
    })
}

/// Прочитать состояние пары без записи и блокировки строки.
pub async fn load_poll_state_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<Option<PollState>, sqlx::Error> {
    validate_key(owner_id, account)?;
    let row = sqlx::query_as::<_, StateRow>(
        "select * from go_usage_poll_state
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(row_state).transpose()
}

/// Записать выбранный источник пары. Смена машины, профиля или ревизии
/// инвалидирует активную попытку старого источника, сохраняя последний успех и
/// уже покрытую последовательность, и оставляет потребность в новом опросе.
pub async fn set_poll_source_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    source: PollSource,
    now: DateTime<Utc>,
) -> Result<SourceUpdate, sqlx::Error> {
    validate_key(owner_id, account)?;
    validate_source(source)?;
    lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
    let row = ensure_state_row_in_tx(&mut *conn, owner_id, account, now).await?;
    let same = row.source_machine_id == Some(source.machine_id)
        && row.source_profile_id == Some(source.profile_id)
        && row.source_binding_revision == Some(source.binding_revision);
    if same {
        if row.last_selected_profile_id != Some(source.profile_id) {
            // Триггер сохранит подтверждённый выбор без перепланирования опроса.
            sqlx::query(
                "update go_usage_poll_state set source_profile_id=source_profile_id
                  where owner_id=$1 and provider=$2 and account=$3",
            )
            .bind(owner_id)
            .bind(PROVIDER)
            .bind(account)
            .execute(&mut *conn)
            .await?;
        }
        return Ok(SourceUpdate {
            changed: false,
            invalidated_attempt: None,
        });
    }
    if let Some(outstanding) = row.outstanding_attempt {
        let attempt = u64::try_from(outstanding).map_err(|_| invalid("invalid poll attempt"))?;
        sqlx::query(
            "update go_usage_poll_state
                set source_machine_id=$3, source_profile_id=$4, source_binding_revision=$5,
                    outstanding_attempt=null, attempt_machine_id=null, attempt_profile_id=null,
                    attempt_binding_revision=null, attempt_connection_id=null,
                    attempt_restore_generation=null, attempt_started_at=null,
                    attempt_reply_deadline=null, attempt_cutoff=null,
                    last_failure_at=$6, last_failure_attempt=$7,
                    last_failure_code='source_changed', last_failure_retry_after_seconds=null,
                    pending_refresh=true, next_due_at=null, updated_at=$6
              where owner_id=$1 and provider=$2 and account=$8",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(source.machine_id)
        .bind(source.profile_id)
        .bind(source.binding_revision)
        .bind(now)
        .bind(outstanding)
        .bind(account)
        .execute(&mut *conn)
        .await?;
        emit_pair_invalidated_if_named_in_tx(&mut *conn, owner_id, account, Uuid::now_v7()).await?;
        return Ok(SourceUpdate {
            changed: true,
            invalidated_attempt: Some(attempt),
        });
    }
    sqlx::query(
        "update go_usage_poll_state
            set source_machine_id=$3, source_profile_id=$4, source_binding_revision=$5,
                pending_refresh=true, next_due_at=null, updated_at=$6
          where owner_id=$1 and provider=$2 and account=$7",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(source.machine_id)
    .bind(source.profile_id)
    .bind(source.binding_revision)
    .bind(now)
    .bind(account)
    .execute(&mut *conn)
    .await?;
    emit_pair_invalidated_if_named_in_tx(&mut *conn, owner_id, account, Uuid::now_v7()).await?;
    Ok(SourceUpdate {
        changed: true,
        invalidated_attempt: None,
    })
}

/// Сохранить объединённую потребность в обновлении и вернуть эффективный срок,
/// рассчитанный для данного минимального интервала. Срок периодического опроса
/// не переписывается: ручная и послетуровая потребность может обогнать периодическую
/// цель только после обязательного пола, backoff и Retry-After.
pub async fn request_poll_with_interval_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    min_interval: StdDuration,
    now: DateTime<Utc>,
) -> Result<PollDemand, sqlx::Error> {
    validate_key(owner_id, account)?;
    lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
    let row = ensure_state_row_in_tx(&mut *conn, owner_id, account, now).await?;
    if !row.pending_refresh {
        sqlx::query(
            "update go_usage_poll_state set pending_refresh=true, updated_at=$3
              where owner_id=$1 and provider=$2 and account=$4",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(now)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    }
    Ok(PollDemand {
        pending_refresh: true,
        active_attempt: row
            .outstanding_attempt
            .map(|attempt| u64::try_from(attempt).map_err(|_| invalid("invalid poll attempt")))
            .transpose()?,
        next_due_at: effective_due_for_row(&row, min_interval, now),
    })
}

/// Сохранить объединённую потребность без доступа к конфигурации интервала:
/// вызывающий планировщик всё равно проверит обязательный срок под замком пары.
pub async fn request_poll_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<PollDemand, sqlx::Error> {
    request_poll_with_interval_in_tx(conn, owner_id, account, StdDuration::ZERO, now).await
}

#[derive(Clone, Copy)]
pub(crate) struct CompletedSource {
    pub machine_id: Option<Uuid>,
    pub profile_id: Option<Uuid>,
    pub activation_epoch: Option<Uuid>,
    pub restore_generation: Option<Uuid>,
    pub synthetic: bool,
    pub confirmed_source_pin_id: Option<i64>,
    pub through_pin_id: Option<i64>,
}

#[cfg(test)]
const SYNTHETIC_COMPLETION: CompletedSource = CompletedSource {
    machine_id: None,
    profile_id: None,
    activation_epoch: None,
    restore_generation: None,
    synthetic: true,
    confirmed_source_pin_id: None,
    through_pin_id: None,
};

/// Под теми же замками сохраняем последовательность, остаток источника и
/// потребность. При смене попытки старая доля после её границы остаётся
/// частью общего остатка, но не долей после новой границы.
async fn advance_completion_with_due_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    source: CompletedSource,
    min_interval: StdDuration,
    now: DateTime<Utc>,
) -> Result<(CompletionAdvance, Option<DateTime<Utc>>), sqlx::Error> {
    validate_key(owner_id, account)?;
    lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
    let row = ensure_state_row_in_tx(&mut *conn, owner_id, account, now).await?;
    let (completion_seq, pending_refresh, active_attempt): (i64, bool, Option<i64>) =
        sqlx::query_as(
            "with advanced as (
               update go_usage_poll_state
                  set completion_seq=completion_seq+1, pending_refresh=true, updated_at=$3
                where owner_id=$1 and provider=$2 and account=$4
                returning completion_seq, pending_refresh, outstanding_attempt
             ), added as (
               insert into go_completed_paid_workload as w (
                 owner_id, provider, account, source_machine_id, source_profile_id,
                 activation_epoch, restore_generation, synthetic, confirmed_source_pin_id, through_pin_id,
                 outstanding_paid, earliest_seq, post_attempt, post_paid, post_earliest_seq)
               select $1,$2,$4,$5,$6,$7,$8,$9,$10,$11,1,completion_seq,outstanding_attempt,
                      case when outstanding_attempt is null then 0 else 1 end,
                      case when outstanding_attempt is not null then completion_seq end
                 from advanced
               on conflict (owner_id, provider, account, source_machine_id, source_profile_id,
                            activation_epoch, restore_generation, synthetic, confirmed_source_pin_id, through_pin_id)
               do update set
                 outstanding_paid=w.outstanding_paid+1,
                 post_attempt=excluded.post_attempt,
                 post_paid=case when w.post_attempt=excluded.post_attempt then w.post_paid+1
                                else excluded.post_paid end,
                 post_earliest_seq=case when w.post_attempt=excluded.post_attempt
                                        then w.post_earliest_seq else excluded.post_earliest_seq end
             )
             select completion_seq, pending_refresh, outstanding_attempt from advanced",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(now)
        .bind(account)
        .bind(source.machine_id)
        .bind(source.profile_id)
        .bind(source.activation_epoch)
        .bind(source.restore_generation)
        .bind(source.synthetic)
        .bind(source.confirmed_source_pin_id)
        .bind(source.through_pin_id)
        .fetch_one(&mut *conn)
        .await?;
    let due = effective_due_for_row(&row, min_interval, now);
    Ok((
        CompletionAdvance {
            completion_seq,
            pending_refresh,
            active_attempt: active_attempt
                .map(|attempt| u64::try_from(attempt).map_err(|_| invalid("invalid poll attempt")))
                .transpose()?,
        },
        due,
    ))
}

pub(crate) async fn record_paid_completion_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    source: CompletedSource,
    now: DateTime<Utc>,
) -> Result<CompletionAdvance, sqlx::Error> {
    let (advance, _) =
        advance_completion_with_due_in_tx(conn, owner_id, account, source, StdDuration::ZERO, now)
            .await?;
    Ok(advance)
}

#[cfg(test)]
pub(crate) async fn advance_completion_and_request_poll_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<CompletionAdvance, sqlx::Error> {
    record_paid_completion_in_tx(conn, owner_id, account, SYNTHETIC_COMPLETION, now).await
}

#[cfg(test)]
pub(crate) async fn advance_completion_and_request_poll_with_interval_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    min_interval: StdDuration,
    now: DateTime<Utc>,
) -> Result<(CompletionAdvance, Option<DateTime<Utc>>), sqlx::Error> {
    advance_completion_with_due_in_tx(
        conn,
        owner_id,
        account,
        SYNTHETIC_COMPLETION,
        min_interval,
        now,
    )
    .await
}

/// Прочитать кандидатов на опрос без блокировки строк опроса. Срок следующего
/// опроса уважается: активная попытка, будущий backoff и отсутствие потребности
/// кандидата не дают.
pub async fn poll_candidates_in_tx(
    conn: &mut PgConnection,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<PollCandidate>, sqlx::Error> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "select owner_id, account from go_usage_poll_state
          where provider=$1 and outstanding_attempt is null
            and (pending_refresh or next_due_at is not null)
            and (next_due_at is null or next_due_at <= $2)
          order by owner_id, account collate \"C\"
          limit $3",
    )
    .bind(PROVIDER)
    .bind(now)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(owner_id, account)| PollCandidate { owner_id, account })
        .collect())
}

/// Страница кандидатов по двоичному порядку `(owner_id, account)` без блокировки строк.
/// Курсор позволяет обойти весь срок даже при малом `limit`, когда первые строки
/// пропущены из-за отсутствующего источника или офлайн-машины.
pub async fn poll_scan_page_in_tx(
    conn: &mut PgConnection,
    now: DateTime<Utc>,
    after: Option<(Uuid, String)>,
    limit: i64,
) -> Result<Vec<PollScanCandidate>, sqlx::Error> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let (after_owner, after_account) = match after {
        Some((owner, account)) => (Some(owner), Some(account)),
        None => (None, None),
    };
    sqlx::query_as(
        "select p.owner_id, p.account, p.source_machine_id, l.activation_epoch,
                coalesce(l.mode = 'named', false) as named
           from go_usage_poll_state p
           left join quota_pair_lifecycle l using (owner_id, provider, account)
          where p.provider=$1 and p.outstanding_attempt is null
            and (p.pending_refresh or (p.next_due_at is not null and p.next_due_at <= $2))
            and ($4::uuid is null
                 or p.owner_id > $4
                 or (p.owner_id = $4 and p.account collate \"C\" > $5))
          order by p.owner_id, p.account collate \"C\"
          limit $3",
    )
    .bind(PROVIDER)
    .bind(now)
    .bind(limit)
    .bind(after_owner)
    .bind(after_account)
    .fetch_all(&mut *conn)
    .await
}

/// Страница активных попыток, у которых истёк срок ответа. Обычный скан кандидатов
/// такие строки не видит; срок снимает отдельный явный проход.
pub async fn expired_poll_page_in_tx(
    conn: &mut PgConnection,
    now: DateTime<Utc>,
    after: Option<(Uuid, String)>,
    limit: i64,
) -> Result<Vec<ExpiredPollCandidate>, sqlx::Error> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let (after_owner, after_account) = match after {
        Some((owner, account)) => (Some(owner), Some(account)),
        None => (None, None),
    };
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "select owner_id, account from go_usage_poll_state
          where provider=$1 and outstanding_attempt is not null
            and attempt_reply_deadline < $2
            and ($4::uuid is null
                 or owner_id > $4
                 or (owner_id = $4 and account collate \"C\" > $5))
          order by owner_id, account collate \"C\"
          limit $3",
    )
    .bind(PROVIDER)
    .bind(now)
    .bind(limit)
    .bind(after_owner)
    .bind(after_account)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(owner_id, account)| ExpiredPollCandidate { owner_id, account })
        .collect())
}

#[derive(sqlx::FromRow)]
pub(crate) struct NamedActivation {
    pub(crate) polling_machine_id: Option<Uuid>,
    pub(crate) activation_epoch: Option<Uuid>,
    pub(crate) confirmation_id: Option<Uuid>,
}

pub(crate) async fn load_named_activation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<Option<NamedActivation>, sqlx::Error> {
    sqlx::query_as(
        "select polling_machine_id, activation_epoch, confirmation_id
           from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2 and mode='named'",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_optional(conn)
    .await
}

#[derive(sqlx::FromRow)]
struct PollDeclaration {
    machine_id: Uuid,
    profile_id: Uuid,
    binding_revision: Uuid,
    source_state: String,
    restore_generation: Uuid,
    connection_id: Uuid,
    account_revision: i64,
    current_revision: Option<i64>,
}

impl PollDeclaration {
    fn matches(&self, source: PollSource, restore_generation: Uuid) -> bool {
        self.source_state == "ready"
            && self.machine_id == source.machine_id
            && self.profile_id == source.profile_id
            && self.binding_revision == source.binding_revision
            && self.restore_generation == restore_generation
    }
}

async fn load_poll_declarations_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<Vec<PollDeclaration>, sqlx::Error> {
    sqlx::query_as(
        "select s.machine_id, s.profile_id, s.binding_revision, s.source_state,
                s.restore_generation, s.connection_id, s.account_revision,
                r.revision as current_revision
           from go_profile_sources s
           join machines m on m.id=s.machine_id
           left join go_account_revisions r on r.machine_id=s.machine_id and r.account=s.account
          where m.owner_id=$1 and s.account=$2
          order by s.machine_id",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_all(conn)
    .await
}

pub(crate) async fn has_unique_poll_declaration_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
    machine: Uuid,
) -> Result<bool, sqlx::Error> {
    let declarations = load_poll_declarations_in_tx(conn, owner, account).await?;
    Ok(matches!(declarations.as_slice(), [source] if source.machine_id == machine))
}

/// Начать попытку под замком пары и строки состояния, повторно проверив срок и
/// отсутствие активной попытки. Живой `completion_seq` атомарно копируется в
/// неизменяемый cutoff попытки, а потребность, которую поглощает эта попытка,
/// очищается; пришедшая позже потребность снова поднимет флаг.
pub async fn start_poll_in_tx(
    conn: &mut PgConnection,
    request: &PollStartRequest,
    now: DateTime<Utc>,
) -> Result<PollStart, sqlx::Error> {
    start_poll_with_policy_in_tx(conn, request, now, None, None).await
}

/// Начать попытку с обязательным минимальным интервалом: ручная и послетуровая
/// потребность обгоняет только периодическую цель, но не пол, backoff и Retry-After.
pub(super) async fn start_scheduled_poll_in_tx(
    conn: &mut PgConnection,
    request: &PollStartRequest,
    now: DateTime<Utc>,
    min_interval: StdDuration,
    candidate: &PollScanCandidate,
) -> Result<PollStart, sqlx::Error> {
    start_poll_with_policy_in_tx(conn, request, now, Some(min_interval), Some(candidate)).await
}

async fn start_poll_with_policy_in_tx(
    conn: &mut PgConnection,
    request: &PollStartRequest,
    now: DateTime<Utc>,
    min_interval: Option<StdDuration>,
    candidate: Option<&PollScanCandidate>,
) -> Result<PollStart, sqlx::Error> {
    validate_key(request.owner_id, &request.account)?;
    if request.connection.machine_id.is_nil()
        || request.connection.connection_id.is_nil()
        || request.restore_generation.is_nil()
    {
        return Err(sqlx::Error::InvalidArgument(
            "invalid poll connection".into(),
        ));
    }
    if request.reply_deadline <= now {
        return Err(sqlx::Error::InvalidArgument(
            "poll reply deadline must be in the future".into(),
        ));
    }
    lock_poll_pair_in_tx(&mut *conn, request.owner_id, &request.account).await?;
    let Some(row) =
        fetch_state_for_update_in_tx(&mut *conn, request.owner_id, &request.account).await?
    else {
        return Ok(PollStart::SourceMissing);
    };
    let Some(source) = row_source(&row)? else {
        return Ok(PollStart::SourceMissing);
    };
    validate_source(source)?;
    let activation = load_named_activation_in_tx(conn, request.owner_id, &request.account).await?;
    let epoch = activation
        .as_ref()
        .and_then(|activation| activation.activation_epoch);
    if candidate.is_some_and(|candidate| {
        candidate.named != activation.is_some() || candidate.activation_epoch != epoch
    }) {
        return Ok(PollStart::NotDue);
    }
    if activation
        .as_ref()
        .is_some_and(|activation| activation.polling_machine_id != Some(source.machine_id))
    {
        return Ok(PollStart::SourceMissing);
    }

    // Если у пары есть объявления, опрашивать можно только единственный
    // текущий готовый источник с тем же поколением восстановления.
    let declarations =
        load_poll_declarations_in_tx(conn, request.owner_id, &request.account).await?;
    let source_revision = match declarations.as_slice() {
        [] => None,
        [declaration] if declaration.matches(source, request.restore_generation) => {
            if declaration.current_revision == Some(declaration.account_revision)
                && declaration.connection_id == request.connection.connection_id
            {
                Some(declaration.account_revision)
            } else {
                None
            }
        }
        _ => return Ok(PollStart::SourceMissing),
    };
    if request.connection.machine_id != source.machine_id {
        return Err(sqlx::Error::InvalidArgument(
            "poll connection machine does not match source".into(),
        ));
    }
    if let Some(attempt) = row.outstanding_attempt {
        let attempt = u64::try_from(attempt).map_err(|_| invalid("invalid poll attempt"))?;
        return Ok(PollStart::Active { attempt });
    }
    if let Some(min_interval) = min_interval {
        let demanded = row.pending_refresh || row.next_due_at.is_some();
        if !demanded {
            return Ok(PollStart::NotDue);
        }
        if !row.pending_refresh && row.next_due_at.is_some_and(|at| at > now) {
            return Ok(PollStart::NotDue);
        }
        if row.last_failure_at.is_some() && row.next_due_at.is_some_and(|at| at > now) {
            return Ok(PollStart::NotDue);
        }
        if mandatory_not_before(&row, min_interval).is_some_and(|at| at > now) {
            return Ok(PollStart::NotDue);
        }
    } else {
        let due = row.next_due_at.is_none_or(|at| at <= now);
        let demanded = row.pending_refresh || row.next_due_at.is_some();
        if !demanded || !due {
            return Ok(PollStart::NotDue);
        }
    }
    let active: i64 = sqlx::query_scalar(
        "select count(*) from go_usage_poll_state
          where provider=$1 and outstanding_attempt is not null
            and attempt_machine_id=$2 and attempt_connection_id=$3",
    )
    .bind(PROVIDER)
    .bind(request.connection.machine_id)
    .bind(request.connection.connection_id)
    .fetch_one(&mut *conn)
    .await?;
    if active >= i64::try_from(super::MAX_GO_USAGE_POLL_RESERVATIONS).unwrap_or(i64::MAX) {
        return Ok(PollStart::Busy);
    }
    let latest =
        u64::try_from(row.latest_attempt).map_err(|_| invalid("invalid latest attempt"))?;
    let attempt = latest
        .checked_add(1)
        .ok_or_else(|| invalid("poll attempt overflow"))?;
    let cutoff = row.completion_seq;
    let attempt_i64 = i64::try_from(attempt).map_err(|_| invalid("poll attempt overflow"))?;
    sqlx::query(
        "update go_usage_poll_state
            set latest_attempt=$3, outstanding_attempt=$3,
                attempt_machine_id=$4, attempt_profile_id=$5, attempt_binding_revision=$6,
                attempt_connection_id=$7, attempt_restore_generation=$8,
                attempt_started_at=$9, attempt_reply_deadline=$10, attempt_cutoff=$11,
                attempt_provenance_attempt=$3, attempt_poll_kind=$13,
                attempt_activation_epoch=$14, attempt_confirmation_id=$15,
                attempt_source_revision=$16,
                pending_refresh=false, next_due_at=null, updated_at=$9
          where owner_id=$1 and provider=$2 and account=$12",
    )
    .bind(request.owner_id)
    .bind(PROVIDER)
    .bind(attempt_i64)
    .bind(source.machine_id)
    .bind(source.profile_id)
    .bind(source.binding_revision)
    .bind(request.connection.connection_id)
    .bind(request.restore_generation)
    .bind(now)
    .bind(request.reply_deadline)
    .bind(cutoff)
    .bind(&request.account)
    .bind(if activation.is_some() {
        "named"
    } else {
        "trial"
    })
    .bind(epoch)
    .bind(activation.and_then(|activation| activation.confirmation_id))
    .bind(source_revision)
    .execute(&mut *conn)
    .await?;
    Ok(PollStart::Started(StartedPoll {
        request: PinnedPollRequest {
            account: request.account.clone(),
            profile_id: source.profile_id,
            binding_revision: source.binding_revision,
            attempt,
            restore_generation: request.restore_generation,
            connection_id: request.connection.connection_id,
        },
        source_machine_id: source.machine_id,
        hub_started_at: now,
        reply_deadline: request.reply_deadline,
        completion_boundary: cutoff,
    }))
}

/// Инвалидировать активные попытки машины, привязанные к прежнему соединению, до
/// допуска нового управляющего потока. Номера попыток сохраняются; следующая
/// попытка получит следующий номер, последний успех и покрытие не стираются.
pub async fn replace_connection_invalidate_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    new_connection_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<InvalidatedPoll>, sqlx::Error> {
    if machine_id.is_nil() || new_connection_id.is_nil() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid connection identity".into(),
        ));
    }
    let mut candidates: Vec<(Uuid, String)> = sqlx::query_as(
        "select owner_id, account from go_usage_poll_state
          where provider=$1 and outstanding_attempt is not null
            and attempt_machine_id=$2 and attempt_connection_id <> $3",
    )
    .bind(PROVIDER)
    .bind(machine_id)
    .bind(new_connection_id)
    .fetch_all(&mut *conn)
    .await?;
    // Порядок пар — двоичный порядок Rust, а не зависящая от локали сортировка БД:
    // встречные операции запирают те же пары в том же порядке.
    candidates.sort_by(|left, right| {
        left.0
            .as_bytes()
            .cmp(right.0.as_bytes())
            .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
    });
    let mut invalidated = Vec::new();
    for (owner_id, account) in candidates {
        lock_poll_pair_in_tx(&mut *conn, owner_id, &account).await?;
        let Some(row) = fetch_state_for_update_in_tx(&mut *conn, owner_id, &account).await? else {
            continue;
        };
        let Some(outstanding) = row.outstanding_attempt else {
            continue;
        };
        if row.attempt_machine_id != Some(machine_id)
            || row.attempt_connection_id == Some(new_connection_id)
        {
            continue;
        }
        let attempt = u64::try_from(outstanding).map_err(|_| invalid("invalid poll attempt"))?;
        settle_failure_in_tx(
            &mut *conn,
            owner_id,
            &account,
            attempt,
            PollFailure::ConnectionReplaced,
            now,
            now,
        )
        .await?;
        sqlx::query(
            "update go_usage_poll_state set pending_refresh=true, updated_at=$3
              where owner_id=$1 and provider=$2 and account=$4",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(now)
        .bind(&account)
        .execute(&mut *conn)
        .await?;
        invalidated.push(InvalidatedPoll {
            owner_id,
            account,
            attempt,
        });
    }
    Ok(invalidated)
}

/// Инвалидировать незавершённые попытки ровно указанного отсоединённого
/// соединения машины. Вызывается после захвата строки машины; пары берутся в
/// двоичном порядке Rust.
pub async fn invalidate_connection_attempts_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    connection_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<InvalidatedPoll>, sqlx::Error> {
    if machine_id.is_nil() || connection_id.is_nil() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid connection identity".into(),
        ));
    }
    let mut candidates: Vec<(Uuid, String)> = sqlx::query_as(
        "select owner_id, account from go_usage_poll_state
          where provider=$1 and outstanding_attempt is not null
            and attempt_machine_id=$2 and attempt_connection_id=$3",
    )
    .bind(PROVIDER)
    .bind(machine_id)
    .bind(connection_id)
    .fetch_all(&mut *conn)
    .await?;
    candidates.sort_by(|left, right| {
        left.0
            .as_bytes()
            .cmp(right.0.as_bytes())
            .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
    });
    let mut invalidated = Vec::new();
    for (owner_id, account) in candidates {
        lock_poll_pair_in_tx(&mut *conn, owner_id, &account).await?;
        let Some(row) = fetch_state_for_update_in_tx(&mut *conn, owner_id, &account).await? else {
            continue;
        };
        let Some(outstanding) = row.outstanding_attempt else {
            continue;
        };
        if row.attempt_machine_id != Some(machine_id)
            || row.attempt_connection_id != Some(connection_id)
        {
            continue;
        }
        let attempt = u64::try_from(outstanding).map_err(|_| invalid("invalid poll attempt"))?;
        settle_failure_in_tx(
            &mut *conn,
            owner_id,
            &account,
            attempt,
            PollFailure::ConnectionReplaced,
            now,
            now,
        )
        .await?;
        sqlx::query(
            "update go_usage_poll_state set pending_refresh=true, updated_at=$3
              where owner_id=$1 and provider=$2 and account=$4",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(now)
        .bind(&account)
        .execute(&mut *conn)
        .await?;
        invalidated.push(InvalidatedPoll {
            owner_id,
            account,
            attempt,
        });
    }
    Ok(invalidated)
}

/// Инвалидировать все незавершённые попытки при старте нового процесса хаба.
/// Порядок замков: строки машин, затем их пары в двоичном порядке Rust, затем
/// строки состояния опроса.
pub async fn invalidate_all_outstanding_in_tx(
    conn: &mut PgConnection,
    now: DateTime<Utc>,
) -> Result<Vec<InvalidatedPoll>, sqlx::Error> {
    let mut machines: Vec<Uuid> = sqlx::query_scalar(
        "select distinct attempt_machine_id from go_usage_poll_state
          where provider=$1 and outstanding_attempt is not null
            and attempt_machine_id is not null",
    )
    .bind(PROVIDER)
    .fetch_all(&mut *conn)
    .await?;
    machines.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    for machine_id in &machines {
        sqlx::query("select id from machines where id=$1 for no key update")
            .bind(machine_id)
            .fetch_optional(&mut *conn)
            .await?;
    }
    let mut candidates: Vec<(Uuid, String)> = sqlx::query_as(
        "select owner_id, account from go_usage_poll_state
          where provider=$1 and outstanding_attempt is not null
            and attempt_machine_id is not null",
    )
    .bind(PROVIDER)
    .fetch_all(&mut *conn)
    .await?;
    // Глобальный порядок пар совпадает с встречными операциями завершения и ответа.
    candidates.sort_by(|left, right| {
        left.0
            .as_bytes()
            .cmp(right.0.as_bytes())
            .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
    });
    let mut invalidated = Vec::new();
    for (owner_id, account) in candidates {
        lock_poll_pair_in_tx(&mut *conn, owner_id, &account).await?;
        let Some(row) = fetch_state_for_update_in_tx(&mut *conn, owner_id, &account).await? else {
            continue;
        };
        let Some(outstanding) = row.outstanding_attempt else {
            continue;
        };
        if row.attempt_machine_id.is_none() {
            return Err(invalid("missing attempt machine"));
        }
        let attempt = u64::try_from(outstanding).map_err(|_| invalid("invalid poll attempt"))?;
        settle_failure_in_tx(
            &mut *conn,
            owner_id,
            &account,
            attempt,
            PollFailure::ConnectionReplaced,
            now,
            now,
        )
        .await?;
        sqlx::query(
            "update go_usage_poll_state set pending_refresh=true, updated_at=$3
              where owner_id=$1 and provider=$2 and account=$4",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(now)
        .bind(&account)
        .execute(&mut *conn)
        .await?;
        invalidated.push(InvalidatedPoll {
            owner_id,
            account,
            attempt,
        });
    }
    Ok(invalidated)
}

async fn settle_failure_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    attempt: u64,
    failure: PollFailure,
    at: DateTime<Utc>,
    next_due_at: DateTime<Utc>,
) -> Result<DateTime<Utc>, sqlx::Error> {
    let (code, retry_after) = failure_code(failure);
    let hard_failure_code = crate::go_accounts::hard_access_from_failure(code).map(|_| code);
    let next_due_at = next_due_after_failure(next_due_at, at, failure)?;
    let attempt_i64 = i64::try_from(attempt).map_err(|_| invalid("invalid poll attempt"))?;
    let retry_after = retry_after.and_then(|seconds| i32::try_from(seconds).ok());
    let result = sqlx::query(
        "update go_usage_poll_state
            set outstanding_attempt=null, attempt_machine_id=null, attempt_profile_id=null,
                attempt_binding_revision=null, attempt_connection_id=null,
                attempt_restore_generation=null, attempt_started_at=null,
                attempt_reply_deadline=null, attempt_cutoff=null,
                last_failure_at=$3, last_failure_attempt=$4, last_failure_code=$5,
                last_failure_retry_after_seconds=$6,
                hard_failure_code=coalesce($9, hard_failure_code),
                next_due_at=$7, updated_at=$3
          where owner_id=$1 and provider=$2 and account=$8 and outstanding_attempt=$4",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(at)
    .bind(attempt_i64)
    .bind(code)
    .bind(retry_after)
    .bind(next_due_at)
    .bind(account)
    .bind(hard_failure_code)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() != 1 {
        return Err(invalid("poll attempt changed under lock"));
    }
    emit_pair_invalidated_if_named_in_tx(&mut *conn, owner_id, account, Uuid::now_v7()).await?;
    Ok(next_due_at)
}

/// Истечь активную попытку по сроку: типизированный таймаут сохраняет последний
/// успех, не двигает покрытие и не считается исчерпанием квоты.
pub async fn expire_poll_attempt_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
    next_due_at: DateTime<Utc>,
) -> Result<Option<ExpiredPoll>, sqlx::Error> {
    validate_key(owner_id, account)?;
    lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
    let Some(row) = fetch_state_for_update_in_tx(&mut *conn, owner_id, account).await? else {
        return Ok(None);
    };
    let Some(outstanding) = row.outstanding_attempt else {
        return Ok(None);
    };
    let Some(deadline) = row.attempt_reply_deadline else {
        return Err(invalid("missing attempt deadline"));
    };
    if now <= deadline {
        return Ok(None);
    }
    let attempt = u64::try_from(outstanding).map_err(|_| invalid("invalid poll attempt"))?;
    let next_due_at = settle_failure_in_tx(
        &mut *conn,
        owner_id,
        account,
        attempt,
        PollFailure::ReplyTimeout,
        now,
        next_due_at,
    )
    .await?;
    Ok(Some(ExpiredPoll {
        attempt,
        next_due_at,
    }))
}

/// Принять один ответ против доверенного контекста после захвата замков пары и
/// состояния. Дополнительная проверка выполняется уже после ожидания замков:
/// так старый ответ не может опубликоваться или потребить попытку после ухода или замены
/// соединения. Отброшенный ответ ничего не пишет; типизированный отказ сохраняет
/// прежний успех и покрытие; успех одной транзакцией пишет авторитетный снимок,
/// обновляет `provider_limits` и историю.
pub async fn record_reply_checked_in_tx<F>(
    conn: &mut PgConnection,
    trust: PollReplyTrust,
    reply: &GoUsagePollResult,
    still_current: F,
) -> Result<RecordedPollReply, sqlx::Error>
where
    F: FnOnce() -> bool,
{
    let limits = crate::config::LimitsConfig::default();
    record_reply_checked_with_limits_in_tx(
        conn,
        trust,
        reply,
        &limits,
        Uuid::now_v7(),
        still_current,
    )
    .await
}

pub(crate) async fn record_reply_checked_with_limits_in_tx<F>(
    conn: &mut PgConnection,
    trust: PollReplyTrust,
    reply: &GoUsagePollResult,
    limits: &crate::config::LimitsConfig,
    correlation_id: Uuid,
    still_current: F,
) -> Result<RecordedPollReply, sqlx::Error>
where
    F: FnOnce() -> bool,
{
    if trust.owner_id.is_nil() {
        return Err(sqlx::Error::InvalidArgument("invalid poll owner".into()));
    }
    if !valid_account(&reply.account) {
        return Ok(RecordedPollReply::Ignored(IgnoreReason::Mismatched));
    }
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from go_usage_poll_state
          where owner_id=$1 and provider=$2 and account=$3)",
    )
    .bind(trust.owner_id)
    .bind(PROVIDER)
    .bind(&reply.account)
    .fetch_one(&mut *conn)
    .await?;
    if !exists {
        return Ok(RecordedPollReply::Ignored(IgnoreReason::Absent));
    }
    lock_poll_pair_in_tx(&mut *conn, trust.owner_id, &reply.account).await?;
    let Some(row) =
        fetch_state_for_update_in_tx(&mut *conn, trust.owner_id, &reply.account).await?
    else {
        return Ok(RecordedPollReply::Ignored(IgnoreReason::Absent));
    };
    if !still_current() {
        return Ok(RecordedPollReply::Ignored(IgnoreReason::WrongContext));
    }
    record_reply_locked_in_tx(&mut *conn, trust, reply, row, limits, correlation_id).await
}

pub async fn record_reply_in_tx(
    conn: &mut PgConnection,
    trust: PollReplyTrust,
    reply: &GoUsagePollResult,
) -> Result<RecordedPollReply, sqlx::Error> {
    record_reply_checked_in_tx(conn, trust, reply, || true).await
}

async fn record_reply_locked_in_tx(
    conn: &mut PgConnection,
    trust: PollReplyTrust,
    reply: &GoUsagePollResult,
    row: StateRow,
    limits: &crate::config::LimitsConfig,
    correlation_id: Uuid,
) -> Result<RecordedPollReply, sqlx::Error> {
    let Some(source) = row_source(&row)? else {
        return Ok(RecordedPollReply::Ignored(IgnoreReason::Absent));
    };
    let pair =
        QuotaPair::new(PROVIDER, row.account.clone()).map_err(|_| invalid("invalid poll pair"))?;
    let latest_attempt =
        u64::try_from(row.latest_attempt).map_err(|_| invalid("invalid latest attempt"))?;
    let stored_attempt = row_attempt(&row)?;
    if stored_attempt.as_ref().is_some_and(|attempt| {
        attempt.machine_id != source.machine_id
            || attempt.request.profile_id != source.profile_id
            || attempt.request.binding_revision != source.binding_revision
            || attempt.request.restore_generation != trust.restore_generation
    }) {
        return Ok(RecordedPollReply::Ignored(IgnoreReason::WrongContext));
    }
    // Объявление источника могло смениться, появиться конфликт или откат
    // поколения восстановления, пока ответ ждал блокировку пары.
    let activation = load_named_activation_in_tx(conn, trust.owner_id, &row.account).await?;
    if activation
        .as_ref()
        .is_some_and(|activation| activation.polling_machine_id != Some(source.machine_id))
    {
        return Ok(RecordedPollReply::Ignored(IgnoreReason::WrongContext));
    }
    let declarations = load_poll_declarations_in_tx(conn, trust.owner_id, &row.account).await?;
    if !declarations.is_empty() {
        let [declaration] = declarations.as_slice() else {
            return Ok(RecordedPollReply::Ignored(IgnoreReason::WrongContext));
        };
        if !declaration.matches(source, trust.restore_generation) {
            return Ok(RecordedPollReply::Ignored(IgnoreReason::WrongContext));
        }
        let installation_restore: Option<Uuid> =
            sqlx::query_scalar("select restore_generation from installation")
                .fetch_optional(&mut *conn)
                .await?;
        if installation_restore != Some(trust.restore_generation) {
            return Ok(RecordedPollReply::Ignored(IgnoreReason::WrongContext));
        }
    }
    let context = TrustedPollContext {
        source: TrustedSource {
            owner_id: trust.owner_id,
            pair,
            machine_id: source.machine_id,
            profile_id: source.profile_id,
            binding_revision: source.binding_revision,
        },
        connection: trust.connection,
        restore_generation: trust.restore_generation,
        latest_attempt,
        outstanding: stored_attempt.map(|attempt| OutstandingAttempt {
            request: attempt.request,
            hub_started_at: attempt.hub_started_at,
            reply_deadline: attempt.reply_deadline,
            completion_boundary: attempt.completion_boundary,
        }),
        hub_received_at: trust.hub_received_at,
    };
    match admit_reply(&context, reply) {
        Admission::Ignored(reason) => Ok(RecordedPollReply::Ignored(reason)),
        Admission::Failed(FailedPoll { attempt, failure }) => {
            let next_due_at = settle_failure_in_tx(
                &mut *conn,
                trust.owner_id,
                &reply.account,
                attempt,
                failure,
                trust.hub_received_at,
                trust.next_due_at,
            )
            .await?;
            Ok(RecordedPollReply::Failed {
                attempt,
                failure,
                next_due_at,
            })
        }
        Admission::Published(snapshot) => {
            let next_due_at = trust.next_due_at.max(trust.hub_received_at);
            publish_snapshot_in_tx(
                &mut *conn,
                trust.owner_id,
                &reply.account,
                &snapshot,
                cfg!(test) && row.completion_seq > 0,
                trust.hub_received_at,
                next_due_at,
                limits,
                correlation_id,
            )
            .await?;
            Ok(RecordedPollReply::Published {
                snapshot,
                next_due_at,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn publish_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    snapshot: &PublishedSnapshot,
    allow_synthetic_coverage: bool,
    received_at: DateTime<Utc>,
    next_due_at: DateTime<Utc>,
    limits: &crate::config::LimitsConfig,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let attempt =
        i64::try_from(snapshot.attempt).map_err(|_| invalid("poll attempt out of range"))?;
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into go_usage_snapshots(
           id, owner_id, provider, account, source_machine_id, connection_id,
           restore_generation, profile_id, binding_revision, attempt,
           hub_started_at, worker_fetched_at, hub_received_at, completion_boundary,
           provider_as_of,
           rolling_status, rolling_percent, rolling_resets_at,
           weekly_status, weekly_percent, weekly_resets_at,
           monthly_status, monthly_percent, monthly_resets_at,
           poll_kind, activation_epoch, confirmation_id, source_revision
         )
         select $1, $2, 'opencode', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
           $15, $16, $17, $18, $19, $20, $21, $22, $23,
           case when attempt_provenance_attempt=$9 then attempt_poll_kind end,
           case when attempt_provenance_attempt=$9 then attempt_activation_epoch end,
           case when attempt_provenance_attempt=$9 then attempt_confirmation_id end,
           case when attempt_provenance_attempt=$9 then attempt_source_revision end
          from go_usage_poll_state
         where owner_id=$2 and provider='opencode' and account=$3 and outstanding_attempt=$9",
    )
    .bind(id)
    .bind(owner_id)
    .bind(account)
    .bind(snapshot.machine_id)
    .bind(snapshot.connection_id)
    .bind(snapshot.restore_generation)
    .bind(snapshot.profile_id)
    .bind(snapshot.binding_revision)
    .bind(attempt)
    .bind(snapshot.hub_started_at)
    .bind(snapshot.worker_fetched_at)
    .bind(snapshot.hub_received_at)
    .bind(snapshot.completion_boundary)
    .bind(snapshot.provider_as_of)
    .bind(status_text(snapshot.rolling.status))
    .bind(i32::from(snapshot.rolling.percent))
    .bind(snapshot.rolling.resets_at)
    .bind(status_text(snapshot.weekly.status))
    .bind(i32::from(snapshot.weekly.percent))
    .bind(snapshot.weekly.resets_at)
    .bind(status_text(snapshot.monthly.status))
    .bind(i32::from(snapshot.monthly.percent))
    .bind(snapshot.monthly.resets_at)
    .execute(&mut *conn)
    .await?;

    let named =
        crate::quota_lifecycle::is_named_pair_in_tx(&mut *conn, owner_id, PROVIDER, account)
            .await?;
    let result = sqlx::query(
        "update go_usage_poll_state
            set outstanding_attempt=null, attempt_machine_id=null, attempt_profile_id=null,
                attempt_binding_revision=null, attempt_connection_id=null,
                attempt_restore_generation=null, attempt_started_at=null,
                attempt_reply_deadline=null, attempt_cutoff=null,
                last_success_attempt=$4, last_success_fetched_at=$5,
                last_success_received_at=$6, last_failure_at=null,
                last_failure_attempt=null, last_failure_code=null,
                last_failure_retry_after_seconds=null, hard_failure_code=null,
                next_due_at=$7, updated_at=$6
          where owner_id=$1 and provider=$2 and account=$3 and outstanding_attempt=$4",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(account)
    .bind(attempt)
    .bind(snapshot.worker_fetched_at)
    .bind(received_at)
    .bind(next_due_at)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() != 1 {
        return Err(invalid("poll attempt changed during publication"));
    }
    let proven = named
        && has_current_named_provenance_in_tx(&mut *conn, owner_id, account, snapshot.attempt)
            .await?;
    if proven || allow_synthetic_coverage {
        // Удаление и перенос затрагивают непересекающиеся строки одного снимка.
        // Успех другой попытки не может использовать старую долю после границы.
        sqlx::query(
            "with matching as (
               select w.*
                 from go_completed_paid_workload w
                 join go_usage_snapshots s using(owner_id, provider, account)
                where w.owner_id=$1 and w.provider=$2 and w.account=$3 and s.attempt=$4
                  and (($5 and w.synthetic) or
                       ($6 and not w.synthetic and w.source_machine_id=s.source_machine_id
                        and w.source_profile_id=s.profile_id and w.activation_epoch=s.activation_epoch
                        and w.restore_generation=s.restore_generation))
             ), retired as (
               delete from go_completed_paid_workload w using matching m
                where (w.owner_id,w.provider,w.account)=(m.owner_id,m.provider,m.account)
                  and (w.source_machine_id,w.source_profile_id,w.activation_epoch,
                       w.restore_generation,w.synthetic,w.confirmed_source_pin_id,w.through_pin_id)
                      is not distinct from
                      (m.source_machine_id,m.source_profile_id,m.activation_epoch,
                       m.restore_generation,m.synthetic,m.confirmed_source_pin_id,m.through_pin_id)
                  and m.post_attempt is distinct from $4
             )
             update go_completed_paid_workload w
                set outstanding_paid=m.post_paid, earliest_seq=m.post_earliest_seq,
                    post_attempt=null, post_paid=0, post_earliest_seq=null
               from matching m
              where (w.owner_id,w.provider,w.account)=(m.owner_id,m.provider,m.account)
                and (w.source_machine_id,w.source_profile_id,w.activation_epoch,
                     w.restore_generation,w.synthetic,w.confirmed_source_pin_id,w.through_pin_id)
                      is not distinct from
                    (m.source_machine_id,m.source_profile_id,m.activation_epoch,
                     m.restore_generation,m.synthetic,m.confirmed_source_pin_id,m.through_pin_id)
                and m.post_attempt=$4",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(account)
        .bind(attempt)
        .bind(allow_synthetic_coverage)
        .bind(proven)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "update go_usage_poll_state p
                set covered_completion_seq=coalesce((
                    select min(w.earliest_seq)-1 from go_completed_paid_workload w
                     where (w.owner_id,w.provider,w.account)=(p.owner_id,p.provider,p.account)
                ),p.completion_seq)
              where p.owner_id=$1 and p.provider=$2 and p.account=$3",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    }
    if named {
        crate::quota_lifecycle::resolve_manual_pi_refusals_in_tx(
            &mut *conn,
            snapshot,
            received_at,
            crate::quota_lifecycle::snapshot_max_age(limits),
        )
        .await?;
        crate::limits::project_published_poll_in_tx(
            &mut *conn,
            owner_id,
            account,
            snapshot,
            limits,
            received_at,
            correlation_id,
            crate::limits::PollPublication::Refresh,
        )
        .await?;
        crate::limits::emit_pair_invalidated(&mut *conn, owner_id, account, correlation_id).await?;
    }
    Ok(())
}

/// Опубликовать текущий успешный снимок при подтверждённом переходе в
/// именованный режим: проекция, история, резерв и будильники получают его
/// ровно в транзакции переключения, не раньше согласия владельца.
pub(crate) async fn publish_transition_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    snapshot: &PublishedSnapshot,
    limits: &crate::config::LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    crate::limits::project_published_poll_in_tx(
        conn,
        owner_id,
        account,
        snapshot,
        limits,
        now,
        correlation_id,
        crate::limits::PollPublication::NamedTransition,
    )
    .await
}

/// Сверить выбранные источники после отчёта объявлений машины: готовое
/// единственное объявление пары становится опросчиком (или обновляет ревизию),
/// исчезнувшее объявление снимает источник без живости старого опроса.
/// Владелец запирается до объявления, пары и очередей.
pub async fn reconcile_declared_sources_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    previous_accounts: &[String],
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    if owner_id.is_nil() || machine_id.is_nil() {
        return Ok(false);
    }
    let current: Vec<String> = sqlx::query_scalar(
        "select s.account
           from go_profile_sources s
           join machines m on m.id=s.machine_id
          where m.owner_id=$1 and s.machine_id=$2 and s.source_state='ready'
          order by s.account",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let affected: std::collections::BTreeSet<String> = previous_accounts
        .iter()
        .chain(current.iter())
        .filter(|account| valid_account(account))
        .cloned()
        .collect();
    let mut changed = false;
    let mut replacements = Vec::new();
    for account in affected {
        lock_poll_pair_in_tx(&mut *conn, owner_id, &account).await?;
        let declarations: Vec<(Uuid, Uuid, Uuid, String)> = sqlx::query_as(
            "select s.machine_id, s.profile_id, s.binding_revision, s.source_state
               from go_profile_sources s
               join machines m on m.id=s.machine_id
               join go_account_revisions ar on ar.machine_id=s.machine_id
                and ar.account=s.account and ar.revision=s.account_revision
              where m.owner_id=$1 and s.account=$2
                and s.restore_generation=(select restore_generation from installation)
              order by s.machine_id",
        )
        .bind(owner_id)
        .bind(&account)
        .fetch_all(&mut *conn)
        .await?;
        let named_machine: Option<Option<Uuid>> = sqlx::query_scalar(
            "select polling_machine_id from quota_pair_lifecycle
              where owner_id=$1 and provider=$2 and account=$3 and mode='named'",
        )
        .bind(owner_id)
        .bind(PROVIDER)
        .bind(&account)
        .fetch_optional(&mut *conn)
        .await?;
        let desired = if let [(machine, profile, binding, state)] = declarations.as_slice()
            && state == "ready"
            && named_machine.is_none_or(|polling| polling == Some(*machine))
        {
            Some(PollSource {
                machine_id: *machine,
                profile_id: *profile,
                binding_revision: *binding,
            })
        } else {
            None
        };
        let state = load_poll_state_in_tx(&mut *conn, owner_id, &account).await?;
        let existing_source = state.as_ref().and_then(|state| state.source);
        let last_selected = state.and_then(|state| state.last_selected_profile_id);
        if existing_source == desired {
            // После обновления схемы новое доверенное объявление может впервые
            // подтвердить уже выбранный источник без изменения его привязки.
            if let Some(source) = desired
                && last_selected != Some(source.profile_id)
            {
                set_poll_source_in_tx(&mut *conn, owner_id, &account, source, now).await?;
            }
            continue;
        }
        // Для пробной пары замену подтверждает выбор нового источника.
        // У именованной пары гасим также права замены, исчезнувшей до опроса.
        let candidate = if named_machine.is_some() {
            desired.or(existing_source)
        } else {
            desired
        };
        if let Some(candidate) = candidate {
            let previous_profile = match (existing_source, desired) {
                (Some(source), Some(_)) => Some(source.profile_id),
                (None, Some(_)) if named_machine.is_none() && last_selected.is_some() => {
                    last_selected
                }
                // Для старых пробных пар без сохранённого выбора остаётся
                // успешный снимок. У именованных пар действуют прежние правила.
                _ => load_latest_snapshot_in_tx(&mut *conn, owner_id, &account)
                    .await?
                    .map(|snapshot| snapshot.profile_id),
            };
            if previous_profile.is_some_and(|profile| profile != candidate.profile_id) {
                // Исчезновение конфликта на другой машине не подтверждает
                // сохранённое объявление о замене на штатном опросчике.
                if named_machine.is_some()
                    && desired.is_some_and(|source| source.machine_id != machine_id)
                {
                    continue;
                }
                replacements.push(account.clone());
            }
        }
        match desired {
            Some(source) => {
                let update =
                    set_poll_source_in_tx(&mut *conn, owner_id, &account, source, now).await?;
                changed |= update.changed;
            }
            None => {
                let Some(row) =
                    fetch_state_for_update_in_tx(&mut *conn, owner_id, &account).await?
                else {
                    continue;
                };
                if row.source_machine_id.is_none() {
                    continue;
                }
                if let Some(outstanding) = row.outstanding_attempt {
                    sqlx::query(
                        "update go_usage_poll_state
                            set source_machine_id=null, source_profile_id=null,
                                source_binding_revision=null, outstanding_attempt=null,
                                attempt_machine_id=null, attempt_profile_id=null,
                                attempt_binding_revision=null, attempt_connection_id=null,
                                attempt_restore_generation=null, attempt_started_at=null,
                                attempt_reply_deadline=null, attempt_cutoff=null,
                                last_failure_at=$4, last_failure_attempt=$5,
                                last_failure_code='source_changed',
                                last_failure_retry_after_seconds=null,
                                pending_refresh=false, next_due_at=null, updated_at=$4
                          where owner_id=$1 and provider=$2 and account=$3",
                    )
                    .bind(owner_id)
                    .bind(PROVIDER)
                    .bind(&account)
                    .bind(now)
                    .bind(outstanding)
                    .execute(&mut *conn)
                    .await?;
                } else {
                    sqlx::query(
                        "update go_usage_poll_state
                            set source_machine_id=null, source_profile_id=null,
                                source_binding_revision=null, pending_refresh=false,
                                next_due_at=null, updated_at=$4
                          where owner_id=$1 and provider=$2 and account=$3",
                    )
                    .bind(owner_id)
                    .bind(PROVIDER)
                    .bind(&account)
                    .bind(now)
                    .execute(&mut *conn)
                    .await?;
                }
                emit_pair_invalidated_if_named_in_tx(
                    &mut *conn,
                    owner_id,
                    &account,
                    Uuid::now_v7(),
                )
                .await?;
                changed = true;
            }
        }
    }
    for account in replacements {
        crate::go_policy::retire_replaced_profile_permissions_in_tx(
            &mut *conn, owner_id, &account, now,
        )
        .await?;
    }
    Ok(changed)
}

/// Прочитать последний авторитетный снимок пары для допуска и показа.
pub async fn load_latest_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<Option<PublishedSnapshot>, sqlx::Error> {
    validate_key(owner_id, account)?;
    let row = sqlx::query_as::<_, SnapshotRow>(
        "select owner_id, account, source_machine_id, connection_id, restore_generation,
                profile_id, binding_revision, attempt, hub_started_at, worker_fetched_at,
                hub_received_at, completion_boundary, provider_as_of,
                rolling_status, rolling_percent, rolling_resets_at,
                weekly_status, weekly_percent, weekly_resets_at,
                monthly_status, monthly_percent, monthly_resets_at
           from go_usage_snapshots
          where owner_id=$1 and provider=$2 and account=$3
          order by attempt desc
          limit 1",
    )
    .bind(owner_id)
    .bind(PROVIDER)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let pair =
        QuotaPair::new(PROVIDER, row.account).map_err(|_| invalid("invalid snapshot pair"))?;
    Ok(Some(PublishedSnapshot {
        owner_id: row.owner_id,
        pair,
        machine_id: row.source_machine_id,
        connection_id: row.connection_id,
        restore_generation: row.restore_generation,
        profile_id: row.profile_id,
        binding_revision: row.binding_revision,
        attempt: u64::try_from(row.attempt).map_err(|_| invalid("invalid snapshot attempt"))?,
        hub_started_at: row.hub_started_at,
        worker_fetched_at: row.worker_fetched_at,
        hub_received_at: row.hub_received_at,
        completion_boundary: row.completion_boundary,
        provider_as_of: row.provider_as_of,
        rolling: super::WindowSnapshot {
            status: parse_status(&row.rolling_status)?,
            percent: u8::try_from(row.rolling_percent)
                .map_err(|_| invalid("invalid rolling percent"))?,
            resets_at: row.rolling_resets_at,
        },
        weekly: super::WindowSnapshot {
            status: parse_status(&row.weekly_status)?,
            percent: u8::try_from(row.weekly_percent)
                .map_err(|_| invalid("invalid weekly percent"))?,
            resets_at: row.weekly_resets_at,
        },
        monthly: super::WindowSnapshot {
            status: parse_status(&row.monthly_status)?,
            percent: u8::try_from(row.monthly_percent)
                .map_err(|_| invalid("invalid monthly percent"))?,
            resets_at: row.monthly_resets_at,
        },
    }))
}

/// Проверить происхождение ровно того успеха, который проверяет вызывающий.
/// Вызывать под замком пары в той же транзакции, что и проверки окон и допуска.
pub async fn has_current_named_provenance_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    attempt: u64,
) -> Result<bool, sqlx::Error> {
    validate_key(owner_id, account)?;
    let attempt = i64::try_from(attempt).map_err(|_| invalid("invalid snapshot attempt"))?;
    sqlx::query_scalar(
        "select exists (
           select 1
             from go_usage_snapshots s
             join go_usage_poll_state p using (owner_id, provider, account)
             join quota_pair_lifecycle l using (owner_id, provider, account)
             join go_profile_sources d on d.machine_id=s.source_machine_id and d.account=s.account
             join machines m on m.id=d.machine_id and m.owner_id=s.owner_id
             join go_account_revisions r on r.machine_id=d.machine_id and r.account=d.account
             join installation i on i.restore_generation=s.restore_generation
            where s.owner_id=$1 and s.provider='opencode' and s.account=$2 and s.attempt=$3
              and p.last_success_attempt=s.attempt and s.attempt <= p.latest_attempt
              and (p.last_failure_attempt is null or p.last_failure_attempt < s.attempt)
              and l.mode='named' and s.poll_kind='named'
              and l.activation_epoch=s.activation_epoch and l.confirmation_id=s.confirmation_id
              and s.attempt > l.activation_attempt_floor
              and s.hub_started_at >= l.activation_established_at
              and l.polling_machine_id=s.source_machine_id
              and p.source_machine_id=s.source_machine_id and p.source_profile_id=s.profile_id
              and p.source_binding_revision=s.binding_revision
              and d.profile_id=s.profile_id and d.binding_revision=s.binding_revision
              and d.source_state='ready' and d.restore_generation=s.restore_generation
              and r.revision=d.account_revision and d.account_revision=s.source_revision
              and not exists (
                  select 1 from go_profile_sources other
                  join machines om on om.id=other.machine_id
                  where om.owner_id=s.owner_id and other.account=s.account
                    and other.machine_id<>s.source_machine_id
              )
         )",
    )
    .bind(owner_id)
    .bind(account)
    .bind(attempt)
    .fetch_one(conn)
    .await
}

#[cfg(test)]
mod tests;
