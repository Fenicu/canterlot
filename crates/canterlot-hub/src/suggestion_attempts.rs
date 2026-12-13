//! Долговечная бронь одной попытки подсказки и её исход для Pi, Codex и OpenCode.
//!
//! Здесь нет ни запуска, ни транспорта, ни текста: только строка на исходный ход
//! (`conversation_id`, `input_command_id`), созданная сервером попытка, явные состояния
//! и отдельные счётчики известного расхода. Того же хода нельзя начать второй раз ни с
//! другого устройства, ни после перезагрузки, ни после выключения и повторного включения
//! согласия: уникальность остаётся на всю жизнь строки, а удаление разговора уносит её
//! каскадом вместе с содержимым.
//!
//! ## Договор с вызывающим
//!
//! Вызывающий сам владеет транзакцией и уже держит свои блокировки провайдера, лимитов и
//! допуска, а также отдельно подтверждает корень владельца, принятую обычную команду,
//! живой супервизор, пустой черновик и право на текущий тариф. `owner_authored` этого не
//! доказывает. Модуль проверяет по базе только то, что может: владельца, разговор,
//! харнесс, принадлежность команды разговору, исходное исполнение и поколение, действующее
//! согласие и единственность брони.
//!
//! Порядок блокировок внутри модуля всегда один: согласие → замок пары «провайдер,
//! аккаунт» → предохранитель → попытка. Замок аккаунта нужен только брони, согласие —
//! брони и выдаче; расчёт и истечение берут предохранитель до попытки. Вызывающий не
//! должен брать эти строки в обратном порядке и не должен держать блокировку дольше
//! короткой транзакции: бронь фиксируется до сетевого вызова, а не после него.
//! Вызовы не ходят в сеть и не ждут её; разговор, команду и исполнение они только читают.
//!
//! Встроенные повторы самого CLI не создают новых строк: одна строка — одна попытка
//! Canterlot на исходный ход, сколько бы запросов ни сделал клиент внутри себя.
//!
//! Отмена и перезапуск не освобождают выданное разрешение: после `granted` отмена
//! возвращает [`CancelOutcome::TooLate`] и ничего не меняет. Просроченная бронь не
//! выдаётся, просроченная выдача при первом же расчёте становится `unknown`, а поздняя
//! квитанция с точной прежней личностью может один раз уточнить такой расход. Повторная
//! квитанция не переписывает счётчики и ничего не начисляет второй раз.
//!
//! `account_binding` — непрозрачный ключ аккаунта от вызывающего, не токен, не почта и не
//! иной секрет. Текста подсказки, черновика, путей, ошибок и идентификаторов авторизации
//! в таблице нет; `model` — только имя ожидаемой модели как неизменяемая привязка.

use std::str::FromStr;

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::suggestion_consent::{Harness, SUPPORTED_NOTICE_VERSION};

/// Сколько живёт подготовка до выдачи разрешения. Просроченная бронь не выдаётся.
pub const RESERVATION_TTL: TimeDelta = TimeDelta::seconds(120);
/// Сколько живёт выданное разрешение до расчёта. Просроченная выдача становится `unknown`.
pub const GRANT_TTL: TimeDelta = TimeDelta::seconds(120);
/// Отрезок, в котором отказы считаются последовательными.
pub const BREAKER_WINDOW: TimeDelta = TimeDelta::minutes(30);
/// Пауза после третьего последовательного отказа.
pub const BREAKER_PAUSE: TimeDelta = TimeDelta::minutes(30);
/// Отказов подряд до паузы.
pub const BREAKER_FAILURES: i32 = 3;
/// Предел одного счётчика: больше одного запроса подсказки он вместить не может.
pub const MAX_TOKENS: i64 = 1_000_000_000_000;
/// Предел служебного идентификатора: провайдер, аккаунт или модель.
pub const MAX_IDENTIFIER_CHARS: usize = 200;

/// Явное состояние строки. До выдачи допустимы только `reserved`, `refused`, `cancelled`;
/// после неё — `granted`, `success`, `error`, `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum State {
    Reserved,
    Granted,
    Refused,
    Cancelled,
    Success,
    Error,
    Unknown,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Reserved => "reserved",
            State::Granted => "granted",
            State::Refused => "refused",
            State::Cancelled => "cancelled",
            State::Success => "success",
            State::Error => "error",
            State::Unknown => "unknown",
        }
    }

    /// Строка уже не изменится сама: отказ, отмена или известный исход.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            State::Refused | State::Cancelled | State::Success | State::Error | State::Unknown
        )
    }

    /// Разрешение уже выдавалось: отмена и отказ после этого невозможны.
    pub fn is_after_grant(self) -> bool {
        matches!(
            self,
            State::Granted | State::Success | State::Error | State::Unknown
        )
    }
}

impl FromStr for State {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "reserved" => Ok(State::Reserved),
            "granted" => Ok(State::Granted),
            "refused" => Ok(State::Refused),
            "cancelled" => Ok(State::Cancelled),
            "success" => Ok(State::Success),
            "error" => Ok(State::Error),
            "unknown" => Ok(State::Unknown),
            other => Err(format!("unknown suggestion attempt state: {other}")),
        }
    }
}

/// Закрытая причина отказа до выдачи. Свободного текста и сырых ошибок здесь нет.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum RefusalReason {
    /// Бронь не успела дойти до выдачи.
    Expired,
    /// Согласие выключили, сменили ревизию или предупреждение.
    ConsentChanged,
    /// У владельца, CLI, провайдера и аккаунта уже была живая попытка.
    Busy,
    /// Предохранитель держит паузу.
    Paused,
    /// Вызывающий не подтвердил допуск или локальные условия.
    Ineligible,
    /// Черновик перестал быть пустым.
    DraftChanged,
    /// Применимые окна лимитов изменились.
    LimitsChanged,
    /// Живой процесс или его граница больше не подтверждены.
    ProcessLost,
}

impl RefusalReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RefusalReason::Expired => "expired",
            RefusalReason::ConsentChanged => "consent_changed",
            RefusalReason::Busy => "busy",
            RefusalReason::Paused => "paused",
            RefusalReason::Ineligible => "ineligible",
            RefusalReason::DraftChanged => "draft_changed",
            RefusalReason::LimitsChanged => "limits_changed",
            RefusalReason::ProcessLost => "process_lost",
        }
    }
}

impl FromStr for RefusalReason {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "expired" => Ok(RefusalReason::Expired),
            "consent_changed" => Ok(RefusalReason::ConsentChanged),
            "busy" => Ok(RefusalReason::Busy),
            "paused" => Ok(RefusalReason::Paused),
            "ineligible" => Ok(RefusalReason::Ineligible),
            "draft_changed" => Ok(RefusalReason::DraftChanged),
            "limits_changed" => Ok(RefusalReason::LimitsChanged),
            "process_lost" => Ok(RefusalReason::ProcessLost),
            other => Err(format!("unknown suggestion refusal reason: {other}")),
        }
    }
}

/// Исход выданной попытки. Неизвестный исход не несёт счётчиков.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Error,
    Unknown,
}

impl Outcome {
    fn state(self) -> State {
        match self {
            Outcome::Success => State::Success,
            Outcome::Error => State::Error,
            Outcome::Unknown => State::Unknown,
        }
    }
}

/// Первый известный расход одной попытки. `None` — счётчика не было, это не ноль.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
}

impl Usage {
    pub const UNKNOWN: Usage = Usage {
        input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
    };

    /// Ни одного известного счётчика: расход неизвестен, а не нулевой.
    pub fn is_unknown(self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
    }

    fn bounded(self) -> bool {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        ]
        .into_iter()
        .flatten()
        .all(|value| (0..=MAX_TOKENS).contains(&value))
    }
}

/// Запрос брони на исходный ход. Идентификатор попытки выбирает сервер, не клиент.
#[derive(Debug, Clone)]
pub struct Reservation {
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub harness: Harness,
    pub input_command_id: Uuid,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    /// Ревизия согласия, которую вызывающий видел и подтвердил.
    pub consent_revision: i64,
    pub provider: String,
    pub account_binding: String,
    pub model: String,
}

impl Reservation {
    /// Неизменяемая личность попытки для выдачи и расчёта.
    pub fn identity(&self, attempt_id: Uuid) -> Identity {
        Identity {
            attempt_id,
            owner_id: self.owner_id,
            conversation_id: self.conversation_id,
            harness: self.harness,
            input_command_id: self.input_command_id,
            execution_id: self.execution_id,
            execution_generation: self.execution_generation,
            provider: self.provider.clone(),
            account_binding: self.account_binding.clone(),
            model: self.model.clone(),
        }
    }
}

/// Точная личность попытки: любое расхождение — отказ, а не новая попытка.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub attempt_id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub harness: Harness,
    pub input_command_id: Uuid,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    pub provider: String,
    pub account_binding: String,
    pub model: String,
}

/// Владелец и разговор, которым принадлежит строка. Для чтения, отмены и отказа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Locator {
    pub attempt_id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
}

/// Сохранённая попытка. Полей с текстом здесь нет и не появится.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub harness: Harness,
    pub input_command_id: Uuid,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    pub consent_revision: i64,
    pub provider: String,
    pub account_binding: String,
    pub model: String,
    pub state: State,
    pub refusal_reason: Option<RefusalReason>,
    pub reserved_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub granted_at: Option<DateTime<Utc>>,
    pub settled_at: Option<DateTime<Utc>>,
    pub usage: Usage,
}

impl Attempt {
    pub fn locator(&self) -> Locator {
        Locator {
            attempt_id: self.id,
            owner_id: self.owner_id,
            conversation_id: self.conversation_id,
        }
    }

    /// Расчёт уже записан: повторная квитанция не меняет счётчики.
    pub fn is_settled(&self) -> bool {
        matches!(self.state, State::Success | State::Error | State::Unknown)
    }
}

/// Отказ в брони. Ни одно значение не раскрывает данные владельца.
#[derive(Debug, thiserror::Error)]
pub enum ReserveError {
    #[error("conversation not found")]
    UnknownConversation,
    #[error("conversation harness mismatch")]
    HarnessMismatch,
    #[error("input command not found")]
    UnknownCommand,
    #[error("input command belongs to another conversation")]
    CommandNotOfConversation,
    #[error("input command is not an ordinary input")]
    CommandNotOrdinary,
    #[error("execution does not match the input command")]
    ExecutionMismatch,
    #[error("invalid attempt binding")]
    InvalidBinding,
    #[error("invalid execution generation")]
    InvalidGeneration,
    #[error("suggestion consent is disabled or stale")]
    ConsentChanged,
    #[error("suggestion account is paused")]
    Paused,
    #[error("this turn was already attempted")]
    AlreadyAttempted,
    #[error("another suggestion attempt is live")]
    Busy,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Выдача или терминальный отказ под теми же блокировками. Отказ фиксируется в строке,
/// поэтому вызывающий коммитит транзакцию и при `Refused`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantOutcome {
    Granted(Attempt),
    Refused(Attempt),
}

#[derive(Debug, thiserror::Error)]
pub enum GrantError {
    #[error("attempt not found")]
    NotFound,
    #[error("attempt identity mismatch")]
    IdentityMismatch,
    #[error("reservation is no longer open")]
    NotReserved,
    #[error("invalid attempt binding")]
    InvalidBinding,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum SettleError {
    #[error("attempt not found")]
    NotFound,
    #[error("attempt identity mismatch")]
    IdentityMismatch,
    #[error("attempt was never granted")]
    NotGranted,
    #[error("invalid or absent usage for the outcome")]
    InvalidUsage,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Строка отменена сейчас или была отменена раньше.
    Cancelled(Attempt),
    /// Разрешение уже выдано или исход уже записан: отмена ничего не освобождает.
    TooLate(Attempt),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefuseOutcome {
    /// Строка отказана сейчас или была отказана раньше.
    Refused(Attempt),
    /// Разрешение уже выдано или исход уже записан: локальный отказ не применяется.
    TooLate(Attempt),
}

#[derive(Debug, thiserror::Error)]
pub enum AttemptError {
    #[error("attempt not found")]
    NotFound,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    owner_id: Uuid,
    conversation_id: Uuid,
    harness: String,
    input_command_id: Uuid,
    execution_id: Uuid,
    execution_generation: i64,
    consent_revision: i64,
    provider: String,
    account_binding: String,
    model: String,
    state: State,
    refusal_reason: Option<RefusalReason>,
    reserved_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    granted_at: Option<DateTime<Utc>>,
    settled_at: Option<DateTime<Utc>>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct CommandRow {
    conversation_id: Option<Uuid>,
    kind: String,
    execution_id: Option<Uuid>,
    execution_generation: Option<i64>,
}

macro_rules! attempt_select {
    ($tail:literal) => {
        concat!(
            "select id, owner_id, conversation_id, harness, input_command_id, ",
            "execution_id, execution_generation, consent_revision, provider, ",
            "account_binding, model, state, refusal_reason, reserved_at, expires_at, ",
            "granted_at, settled_at, input_tokens, output_tokens, cache_read_tokens, ",
            "cache_write_tokens from suggestion_attempts ",
            $tail
        )
    };
}

fn map_attempt(row: Row) -> Result<Attempt, sqlx::Error> {
    let harness: Harness = row
        .harness
        .parse()
        .map_err(|_| sqlx::Error::Protocol("unknown suggestion attempt harness".into()))?;
    Ok(Attempt {
        id: row.id,
        owner_id: row.owner_id,
        conversation_id: row.conversation_id,
        harness,
        input_command_id: row.input_command_id,
        execution_id: row.execution_id,
        execution_generation: row.execution_generation,
        consent_revision: row.consent_revision,
        provider: row.provider,
        account_binding: row.account_binding,
        model: row.model,
        state: row.state,
        refusal_reason: row.refusal_reason,
        reserved_at: row.reserved_at,
        expires_at: row.expires_at,
        granted_at: row.granted_at,
        settled_at: row.settled_at,
        usage: Usage {
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cache_read_tokens: row.cache_read_tokens,
            cache_write_tokens: row.cache_write_tokens,
        },
    })
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_IDENTIFIER_CHARS
        && !value.chars().any(char::is_control)
}

fn binding(request: &Reservation) -> bool {
    identifier(&request.provider)
        && identifier(&request.account_binding)
        && identifier(&request.model)
}

fn identity_binding(identity: &Identity) -> bool {
    identifier(&identity.provider)
        && identifier(&identity.account_binding)
        && identifier(&identity.model)
}

fn same_identity(row: &Attempt, identity: &Identity) -> bool {
    row.id == identity.attempt_id
        && row.owner_id == identity.owner_id
        && row.conversation_id == identity.conversation_id
        && row.harness == identity.harness
        && row.input_command_id == identity.input_command_id
        && row.execution_id == identity.execution_id
        && row.execution_generation == identity.execution_generation
        && row.provider == identity.provider
        && row.account_binding == identity.account_binding
        && row.model == identity.model
}

fn locator_of(identity: &Identity) -> Locator {
    Locator {
        attempt_id: identity.attempt_id,
        owner_id: identity.owner_id,
        conversation_id: identity.conversation_id,
    }
}

fn is_foreign_key(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23503"))
}

struct BreakerKey<'a> {
    owner_id: Uuid,
    harness: Harness,
    provider: &'a str,
    account_binding: &'a str,
}

/// Строка предохранителя всегда существует и заблокирована до строки попытки: порядок
/// блокировок одинаков во всех путях, поэтому одновременный расчёт не может поменяться
/// местами и заклинить.
async fn lock_breaker(
    conn: &mut PgConnection,
    key: &BreakerKey<'_>,
) -> Result<(i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>), sqlx::Error> {
    sqlx::query(
        "insert into suggestion_attempt_breakers
             (owner_id, harness, provider, account_binding)
         values ($1, $2, $3, $4)
         on conflict do nothing",
    )
    .bind(key.owner_id)
    .bind(key.harness.as_str())
    .bind(key.provider)
    .bind(key.account_binding)
    .execute(&mut *conn)
    .await?;
    sqlx::query_as(
        "select failure_streak, last_failure_at, paused_until
           from suggestion_attempt_breakers
          where owner_id = $1 and harness = $2 and provider = $3
            and account_binding = $4
            for update",
    )
    .bind(key.owner_id)
    .bind(key.harness.as_str())
    .bind(key.provider)
    .bind(key.account_binding)
    .fetch_one(&mut *conn)
    .await
}

async fn fail_breaker(
    conn: &mut PgConnection,
    key: &BreakerKey<'_>,
    streak: i32,
    last_failure_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let streak = match last_failure_at {
        Some(last) if now <= last + BREAKER_WINDOW => (streak + 1).min(BREAKER_FAILURES),
        _ => 1,
    };
    let paused_until = (streak >= BREAKER_FAILURES).then_some(now + BREAKER_PAUSE);
    sqlx::query(
        "update suggestion_attempt_breakers
            set failure_streak = $5, last_failure_at = $6, paused_until = $7
          where owner_id = $1 and harness = $2 and provider = $3
            and account_binding = $4",
    )
    .bind(key.owner_id)
    .bind(key.harness.as_str())
    .bind(key.provider)
    .bind(key.account_binding)
    .bind(streak)
    .bind(now)
    .bind(paused_until)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn reset_breaker(conn: &mut PgConnection, key: &BreakerKey<'_>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update suggestion_attempt_breakers
            set failure_streak = 0, last_failure_at = null, paused_until = null
          where owner_id = $1 and harness = $2 and provider = $3
            and account_binding = $4",
    )
    .bind(key.owner_id)
    .bind(key.harness.as_str())
    .bind(key.provider)
    .bind(key.account_binding)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn lock_attempt(
    conn: &mut PgConnection,
    locator: Locator,
) -> Result<Option<Attempt>, sqlx::Error> {
    let row: Option<Row> = sqlx::query_as(attempt_select!(
        "where id = $1 and owner_id = $2 and conversation_id = $3 for update"
    ))
    .bind(locator.attempt_id)
    .bind(locator.owner_id)
    .bind(locator.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(map_attempt).transpose()
}

async fn refuse_row(
    conn: &mut PgConnection,
    id: Uuid,
    reason: RefusalReason,
) -> Result<Attempt, sqlx::Error> {
    let row: Row = sqlx::query_as(
        "update suggestion_attempts
            set state = 'refused', refusal_reason = $2
          where id = $1
          returning *",
    )
    .bind(id)
    .bind(reason.as_str())
    .fetch_one(&mut *conn)
    .await?;
    map_attempt(row)
}

async fn update_state_and_usage(
    conn: &mut PgConnection,
    id: Uuid,
    outcome: Outcome,
    usage: Usage,
    now: DateTime<Utc>,
) -> Result<Row, sqlx::Error> {
    sqlx::query_as(
        "update suggestion_attempts
            set state = $2, settled_at = $3, input_tokens = $4, output_tokens = $5,
                cache_read_tokens = $6, cache_write_tokens = $7
          where id = $1
          returning *",
    )
    .bind(id)
    .bind(outcome.state().as_str())
    .bind(now)
    .bind(usage.input_tokens)
    .bind(usage.output_tokens)
    .bind(usage.cache_read_tokens)
    .bind(usage.cache_write_tokens)
    .fetch_one(&mut *conn)
    .await
}

/// Резервирует единственную попытку для хода в транзакции вызывающего.
///
/// Сначала под блокировкой перечитываются согласие, пара «провайдер, аккаунт» и
/// предохранитель, затем проверяется отсутствие живой попытки у той же пары, и только
/// потом вставляется строка с серверным `id`. Проигравшая гонку сторона получает
/// [`ReserveError::AlreadyAttempted`] или [`ReserveError::Busy`] и не пишет ничего.
/// Выдавать разрешение отсюда нельзя: для этого нужен отдельный [`grant_in_tx`].
pub async fn reserve_in_tx(
    conn: &mut PgConnection,
    request: &Reservation,
    now: DateTime<Utc>,
) -> Result<Attempt, ReserveError> {
    if request.execution_generation <= 0 {
        return Err(ReserveError::InvalidGeneration);
    }
    if request.consent_revision <= 0 {
        return Err(ReserveError::ConsentChanged);
    }
    if !binding(request) {
        return Err(ReserveError::InvalidBinding);
    }

    let conversation: Option<(Uuid, String)> =
        sqlx::query_as("select owner_id, harness from conversations where id = $1")
            .bind(request.conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((owner_id, harness)) = conversation else {
        return Err(ReserveError::UnknownConversation);
    };
    if owner_id != request.owner_id {
        return Err(ReserveError::UnknownConversation);
    }
    if harness != request.harness.as_str() {
        return Err(ReserveError::HarnessMismatch);
    }

    let command: Option<CommandRow> = sqlx::query_as(
        "select conversation_id, kind, execution_id, execution_generation
           from commands where id = $1",
    )
    .bind(request.input_command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(command) = command else {
        return Err(ReserveError::UnknownCommand);
    };
    if command.conversation_id != Some(request.conversation_id) {
        return Err(ReserveError::CommandNotOfConversation);
    }
    if command.kind != "deliver_input" {
        return Err(ReserveError::CommandNotOrdinary);
    }
    if command.execution_id != Some(request.execution_id)
        || command.execution_generation != Some(request.execution_generation)
    {
        return Err(ReserveError::ExecutionMismatch);
    }

    let execution: Option<(Uuid, i64)> =
        sqlx::query_as("select conversation_id, generation from executions where id = $1")
            .bind(request.execution_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((execution_conversation, execution_generation)) = execution else {
        return Err(ReserveError::ExecutionMismatch);
    };
    if execution_conversation != request.conversation_id
        || execution_generation != request.execution_generation
    {
        return Err(ReserveError::ExecutionMismatch);
    }

    let consent: Option<(bool, i64, Option<i32>)> = sqlx::query_as(
        "select enabled, revision, notice_version from suggestion_consent
          where owner_id = $1 and harness = $2
            for update",
    )
    .bind(request.owner_id)
    .bind(request.harness.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((enabled, revision, notice_version)) = consent else {
        return Err(ReserveError::ConsentChanged);
    };
    if !enabled
        || revision != request.consent_revision
        || notice_version != Some(SUPPORTED_NOTICE_VERSION)
    {
        return Err(ReserveError::ConsentChanged);
    }

    // Замок на пару провайдера и аккаунта: одна живая попытка на все CLI и устройства.
    sqlx::query(
        "insert into suggestion_attempt_accounts (owner_id, provider, account_binding)
         values ($1, $2, $3)
         on conflict do nothing",
    )
    .bind(request.owner_id)
    .bind(&request.provider)
    .bind(&request.account_binding)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "select 1 from suggestion_attempt_accounts
          where owner_id = $1 and provider = $2 and account_binding = $3
            for update",
    )
    .bind(request.owner_id)
    .bind(&request.provider)
    .bind(&request.account_binding)
    .fetch_one(&mut *conn)
    .await?;

    let key = BreakerKey {
        owner_id: request.owner_id,
        harness: request.harness,
        provider: &request.provider,
        account_binding: &request.account_binding,
    };
    let (_, _, paused_until) = lock_breaker(conn, &key).await?;
    if paused_until.is_some_and(|until| until > now) {
        return Err(ReserveError::Paused);
    }

    // Повтор того же хода не лечится ревизией согласия: строка — вечная могила хода.
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from suggestion_attempts
          where conversation_id = $1 and input_command_id = $2",
    )
    .bind(request.conversation_id)
    .bind(request.input_command_id)
    .fetch_optional(&mut *conn)
    .await?;
    if existing.is_some() {
        return Err(ReserveError::AlreadyAttempted);
    }

    let busy: bool = sqlx::query_scalar(
        "select exists(select 1 from suggestion_attempts
                        where owner_id = $1 and provider = $2 and account_binding = $3
                          and state in ('reserved', 'granted')
                          and expires_at > $4)",
    )
    .bind(request.owner_id)
    .bind(&request.provider)
    .bind(&request.account_binding)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    if busy {
        return Err(ReserveError::Busy);
    }

    let expires_at = now + RESERVATION_TTL;
    let row: Option<Row> = sqlx::query_as(
        "insert into suggestion_attempts
             (id, owner_id, conversation_id, harness, input_command_id, execution_id,
              execution_generation, consent_revision, provider, account_binding, model,
              state, reserved_at, expires_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'reserved', $12, $13)
         on conflict (conversation_id, input_command_id) do nothing
         returning *",
    )
    .bind(Uuid::now_v7())
    .bind(request.owner_id)
    .bind(request.conversation_id)
    .bind(request.harness.as_str())
    .bind(request.input_command_id)
    .bind(request.execution_id)
    .bind(request.execution_generation)
    .bind(request.consent_revision)
    .bind(&request.provider)
    .bind(&request.account_binding)
    .bind(&request.model)
    .bind(now)
    .bind(expires_at)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| {
        if is_foreign_key(&error) {
            ReserveError::UnknownConversation
        } else {
            ReserveError::Db(error)
        }
    })?;
    let Some(row) = row else {
        return Err(ReserveError::AlreadyAttempted);
    };
    map_attempt(row).map_err(ReserveError::Db)
}

/// Выдаёт разрешение ровно один раз и под теми же блокировками согласия и предохранителя.
///
/// Просроченная, отменённая или уже выданная бронь не выдаётся. Смена согласия, пауза
/// предохранителя или истёкший срок фиксируются как терминальный отказ в самой строке,
/// поэтому вызывающий обязан закоммитить транзакцию и при [`GrantOutcome::Refused`].
/// Отмена, пришедшая одновременно с выдачей, выигрывает только целиком: одно из двух
/// действий видит чужое состояние и не освобождает разрешение.
pub async fn grant_in_tx(
    conn: &mut PgConnection,
    identity: &Identity,
    now: DateTime<Utc>,
) -> Result<GrantOutcome, GrantError> {
    if !identity_binding(identity) {
        return Err(GrantError::InvalidBinding);
    }
    // Ключи блокировок берутся из сохранённой строки, а не из заявки вызывающего:
    // чужая личность не должна создавать строки предохранителя у чужого владельца.
    let stored: Option<(Uuid, String, i64, String, String)> = sqlx::query_as(
        "select owner_id, harness, consent_revision, provider, account_binding
           from suggestion_attempts where id = $1",
    )
    .bind(identity.attempt_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, harness, consent_revision, provider, account_binding)) = stored else {
        return Err(GrantError::NotFound);
    };
    let harness: Harness = harness
        .parse()
        .map_err(|_| sqlx::Error::Protocol("unknown suggestion attempt harness".into()))?;
    // Согласие берётся первым в том же порядке, что и при брони: смена настройки
    // с другого устройства либо ждёт эту транзакцию, либо видна ей целиком.
    let consent: Option<(bool, i64, Option<i32>)> = sqlx::query_as(
        "select enabled, revision, notice_version from suggestion_consent
          where owner_id = $1 and harness = $2
            for update",
    )
    .bind(owner_id)
    .bind(harness.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let key = BreakerKey {
        owner_id,
        harness,
        provider: &provider,
        account_binding: &account_binding,
    };
    let (_, _, paused_until) = lock_breaker(conn, &key).await?;

    let Some(row) = lock_attempt(conn, locator_of(identity)).await? else {
        return Err(GrantError::NotFound);
    };
    if !same_identity(&row, identity) {
        return Err(GrantError::IdentityMismatch);
    }
    if row.state != State::Reserved {
        return Err(GrantError::NotReserved);
    }
    if now >= row.expires_at {
        let refused = refuse_row(conn, row.id, RefusalReason::Expired).await?;
        return Ok(GrantOutcome::Refused(refused));
    }
    let consent_ok = matches!(
        consent,
        Some((true, revision, Some(notice)))
            if notice == SUPPORTED_NOTICE_VERSION && revision == consent_revision
    );
    if !consent_ok {
        let refused = refuse_row(conn, row.id, RefusalReason::ConsentChanged).await?;
        return Ok(GrantOutcome::Refused(refused));
    }
    if paused_until.is_some_and(|until| until > now) {
        let refused = refuse_row(conn, row.id, RefusalReason::Paused).await?;
        return Ok(GrantOutcome::Refused(refused));
    }

    let row: Row = sqlx::query_as(
        "update suggestion_attempts
            set state = 'granted', granted_at = $2, expires_at = $3
          where id = $1 and state = 'reserved'
          returning *",
    )
    .bind(row.id)
    .bind(now)
    .bind(now + GRANT_TTL)
    .fetch_one(&mut *conn)
    .await?;
    Ok(GrantOutcome::Granted(
        map_attempt(row).map_err(GrantError::Db)?,
    ))
}

/// Записывает первый известный исход выданной попытки.
///
/// `unknown` сохраняет отсутствие счётчиков; `error` и `success` записывают известные
/// счётчики, в том числе для отброшенного ответа. Поздняя квитанция с точной прежней
/// личностью может один раз уточнить `unknown`; после этого счётчики не переписываются,
/// а повтор не начисляет расход второй раз. Для невыданной строки исход не принимается.
/// Просроченная выдача сначала становится `unknown`, затем та же квитанция может её
/// уточнить — разрешение заново не выдаётся.
pub async fn settle_in_tx(
    conn: &mut PgConnection,
    identity: &Identity,
    outcome: Outcome,
    usage: Usage,
    now: DateTime<Utc>,
) -> Result<Attempt, SettleError> {
    if !usage.bounded() {
        return Err(SettleError::InvalidUsage);
    }
    if outcome == Outcome::Unknown && !usage.is_unknown() {
        return Err(SettleError::InvalidUsage);
    }

    // Предохранитель берётся до строки попытки, как и во всех остальных путях.
    let key_row: Option<(Uuid, String, String, String)> = sqlx::query_as(
        "select owner_id, harness, provider, account_binding
           from suggestion_attempts where id = $1",
    )
    .bind(identity.attempt_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, harness, provider, account_binding)) = key_row else {
        return Err(SettleError::NotFound);
    };
    let harness: Harness = harness
        .parse()
        .map_err(|_| sqlx::Error::Protocol("unknown suggestion attempt harness".into()))?;
    let key = BreakerKey {
        owner_id,
        harness,
        provider: &provider,
        account_binding: &account_binding,
    };
    let (streak, last_failure_at, _) = lock_breaker(conn, &key).await?;

    let Some(attempt) = lock_attempt(conn, locator_of(identity)).await? else {
        return Err(SettleError::NotFound);
    };
    if !same_identity(&attempt, identity) {
        return Err(SettleError::IdentityMismatch);
    }

    match attempt.state {
        State::Reserved | State::Refused | State::Cancelled => Err(SettleError::NotGranted),
        State::Success | State::Error => Ok(attempt),
        State::Unknown => {
            if outcome == Outcome::Unknown {
                return Ok(attempt);
            }
            // Поздняя квитанция уточняет неизвестный расход один раз.
            let row = update_state_and_usage(conn, attempt.id, outcome, usage, now).await?;
            if outcome == Outcome::Success {
                reset_breaker(conn, &key).await?;
            }
            map_attempt(row).map_err(SettleError::Db)
        }
        State::Granted => {
            if now >= attempt.expires_at {
                // Истёкшая выдача сначала становится неизвестной и считается отказом,
                // затем та же квитанция может один раз её уточнить.
                let row: Row = sqlx::query_as(
                    "update suggestion_attempts
                        set state = 'unknown', settled_at = $2
                      where id = $1
                      returning *",
                )
                .bind(attempt.id)
                .bind(now)
                .fetch_one(&mut *conn)
                .await?;
                fail_breaker(conn, &key, streak, last_failure_at, now).await?;
                if outcome == Outcome::Unknown {
                    return map_attempt(row).map_err(SettleError::Db);
                }
                let row = update_state_and_usage(conn, attempt.id, outcome, usage, now).await?;
                if outcome == Outcome::Success {
                    reset_breaker(conn, &key).await?;
                }
                return map_attempt(row).map_err(SettleError::Db);
            }
            let row = update_state_and_usage(conn, attempt.id, outcome, usage, now).await?;
            match outcome {
                Outcome::Success => reset_breaker(conn, &key).await?,
                Outcome::Error | Outcome::Unknown => {
                    fail_breaker(conn, &key, streak, last_failure_at, now).await?;
                }
            }
            map_attempt(row).map_err(SettleError::Db)
        }
    }
}

/// Отменяет бронь до выдачи. После выдачи отмена опаздывает и ничего не освобождает.
pub async fn cancel_in_tx(
    conn: &mut PgConnection,
    locator: Locator,
) -> Result<CancelOutcome, AttemptError> {
    let Some(attempt) = lock_attempt(conn, locator).await? else {
        return Err(AttemptError::NotFound);
    };
    match attempt.state {
        State::Cancelled => Ok(CancelOutcome::Cancelled(attempt)),
        State::Reserved => {
            let row: Row = sqlx::query_as(
                "update suggestion_attempts
                    set state = 'cancelled'
                  where id = $1
                  returning *",
            )
            .bind(attempt.id)
            .fetch_one(&mut *conn)
            .await?;
            Ok(CancelOutcome::Cancelled(
                map_attempt(row).map_err(AttemptError::Db)?,
            ))
        }
        _ => Ok(CancelOutcome::TooLate(attempt)),
    }
}

/// Фиксирует локальный отказ до выдачи. После выдачи локальный отказ не применяется.
///
/// Сюда идут отсутствие допуска, изменившийся черновик и другие локальные условия:
/// они не считаются отказом генератора и не двигают предохранитель.
pub async fn refuse_in_tx(
    conn: &mut PgConnection,
    locator: Locator,
    reason: RefusalReason,
) -> Result<RefuseOutcome, AttemptError> {
    let Some(attempt) = lock_attempt(conn, locator).await? else {
        return Err(AttemptError::NotFound);
    };
    match attempt.state {
        State::Refused => Ok(RefuseOutcome::Refused(attempt)),
        State::Reserved => Ok(RefuseOutcome::Refused(
            refuse_row(conn, attempt.id, reason).await?,
        )),
        _ => Ok(RefuseOutcome::TooLate(attempt)),
    }
}

/// Переводит просроченную бронь в отказ, а просроченную выдачу — в `unknown`.
///
/// Счётчики при этом не выдумываются. Повторный вызов ничего не меняет. Отдельного
/// планировщика здесь нет: вызывающий зовёт это, когда сам заметил истечение срока.
pub async fn expire_in_tx(
    conn: &mut PgConnection,
    locator: Locator,
    now: DateTime<Utc>,
) -> Result<Attempt, AttemptError> {
    let before: Option<(Uuid, String, String, String, State)> = sqlx::query_as(
        "select owner_id, harness, provider, account_binding, state
           from suggestion_attempts
          where id = $1 and owner_id = $2 and conversation_id = $3",
    )
    .bind(locator.attempt_id)
    .bind(locator.owner_id)
    .bind(locator.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, harness, provider, account_binding, state)) = before else {
        return Err(AttemptError::NotFound);
    };

    // Предохранитель нужен только уже выданной строке, и только до её блокировки.
    let breaker = if state == State::Granted {
        let harness: Harness = harness
            .parse()
            .map_err(|_| sqlx::Error::Protocol("unknown suggestion attempt harness".into()))?;
        let key = BreakerKey {
            owner_id,
            harness,
            provider: &provider,
            account_binding: &account_binding,
        };
        let values = lock_breaker(conn, &key).await?;
        Some((key, values))
    } else {
        None
    };

    let Some(attempt) = lock_attempt(conn, locator).await? else {
        return Err(AttemptError::NotFound);
    };
    if now < attempt.expires_at {
        return Ok(attempt);
    }
    match attempt.state {
        State::Reserved => refuse_row(conn, attempt.id, RefusalReason::Expired)
            .await
            .map_err(AttemptError::Db),
        State::Granted => {
            // Строка могла стать выданной уже после чтения без блокировки: тогда
            // предохранитель не взят, и менять расход здесь нельзя — следующий вызов
            // увидит состояние целиком.
            let Some((key, (streak, last_failure_at, _))) = breaker else {
                return Ok(attempt);
            };
            let row: Row = sqlx::query_as(
                "update suggestion_attempts
                    set state = 'unknown', settled_at = $2
                  where id = $1
                  returning *",
            )
            .bind(attempt.id)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?;
            fail_breaker(conn, &key, streak, last_failure_at, now).await?;
            map_attempt(row).map_err(AttemptError::Db)
        }
        _ => Ok(attempt),
    }
}

/// Читает строку владельца и разговора без блокировки.
pub async fn read_in_tx(
    conn: &mut PgConnection,
    locator: Locator,
) -> Result<Option<Attempt>, sqlx::Error> {
    let row: Option<Row> = sqlx::query_as(attempt_select!(
        "where id = $1 and owner_id = $2 and conversation_id = $3"
    ))
    .bind(locator.attempt_id)
    .bind(locator.owner_id)
    .bind(locator.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(map_attempt).transpose()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::TimeZone;
    use sqlx::PgPool;
    use tokio::sync::Barrier;

    use super::*;
    use crate::suggestion_consent::{self, PutConsent, SUPPORTED_NOTICE_VERSION};

    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 14, 9, 0, 0).unwrap() + TimeDelta::minutes(minutes)
    }

    struct Fixture {
        pool: PgPool,
        owner: Uuid,
        machine: Uuid,
        conversation: Uuid,
        execution: Uuid,
        command: Uuid,
        harness: Harness,
    }

    async fn fixture(pool: &PgPool, harness: Harness) -> Fixture {
        let owner = Uuid::now_v7();
        let machine = Uuid::now_v7();
        sqlx::query("insert into owners (id) values ($1)")
            .bind(owner)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("insert into machines (id, owner_id, name) values ($1, $2, 'synthetic')")
            .bind(machine)
            .bind(owner)
            .execute(pool)
            .await
            .unwrap();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        let command = Uuid::now_v7();
        sqlx::query(
            "insert into conversations (id, owner_id, machine_id, harness, workdir)
             values ($1, $2, $3, $4, '/tmp/w')",
        )
        .bind(conversation)
        .bind(owner)
        .bind(machine)
        .bind(harness.as_str())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into executions (id, conversation_id, generation, state)
             values ($1, $2, 1, 'running')",
        )
        .bind(execution)
        .bind(conversation)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into commands
                 (id, machine_id, conversation_id, execution_id, execution_generation,
                  kind, payload, delivery_state)
             values ($1, $2, $3, $4, 1, 'deliver_input', '{}', 'completed')",
        )
        .bind(command)
        .bind(machine)
        .bind(conversation)
        .bind(execution)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, $2, true, 1, $3)",
        )
        .bind(owner)
        .bind(harness.as_str())
        .bind(SUPPORTED_NOTICE_VERSION)
        .execute(pool)
        .await
        .unwrap();
        Fixture {
            pool: pool.clone(),
            owner,
            machine,
            conversation,
            execution,
            command,
            harness,
        }
    }

    impl Fixture {
        fn reservation(&self) -> Reservation {
            self.reservation_for(self.command)
        }

        fn reservation_for(&self, command: Uuid) -> Reservation {
            Reservation {
                owner_id: self.owner,
                conversation_id: self.conversation,
                harness: self.harness,
                input_command_id: command,
                execution_id: self.execution,
                execution_generation: 1,
                consent_revision: 1,
                provider: "openai".into(),
                account_binding: "account-a".into(),
                model: "gpt-6".into(),
            }
        }

        /// Новый обычный ход в том же разговоре.
        async fn next_command(&self) -> Uuid {
            let command = Uuid::now_v7();
            sqlx::query(
                "insert into commands
                     (id, machine_id, conversation_id, execution_id, execution_generation,
                      kind, payload, delivery_state)
                 values ($1, $2, $3, $4, 1, 'deliver_input', '{}', 'completed')",
            )
            .bind(command)
            .bind(self.machine)
            .bind(self.conversation)
            .bind(self.execution)
            .execute(&self.pool)
            .await
            .unwrap();
            command
        }

        /// Разговор того же владельца с другим CLI и тем же аккаунтом.
        async fn turn(&self, harness: Harness) -> Reservation {
            sqlx::query(
                "insert into suggestion_consent
                     (owner_id, harness, enabled, revision, notice_version)
                 values ($1, $2, true, 1, $3)
                 on conflict (owner_id, harness) do nothing",
            )
            .bind(self.owner)
            .bind(harness.as_str())
            .bind(SUPPORTED_NOTICE_VERSION)
            .execute(&self.pool)
            .await
            .unwrap();
            let conversation = Uuid::now_v7();
            let execution = Uuid::now_v7();
            let command = Uuid::now_v7();
            sqlx::query(
                "insert into conversations (id, owner_id, machine_id, harness, workdir)
                 values ($1, $2, $3, $4, '/tmp/w')",
            )
            .bind(conversation)
            .bind(self.owner)
            .bind(self.machine)
            .bind(harness.as_str())
            .execute(&self.pool)
            .await
            .unwrap();
            sqlx::query(
                "insert into executions (id, conversation_id, generation, state)
                 values ($1, $2, 1, 'running')",
            )
            .bind(execution)
            .bind(conversation)
            .execute(&self.pool)
            .await
            .unwrap();
            sqlx::query(
                "insert into commands
                     (id, machine_id, conversation_id, execution_id, execution_generation,
                      kind, payload, delivery_state)
                 values ($1, $2, $3, $4, 1, 'deliver_input', '{}', 'completed')",
            )
            .bind(command)
            .bind(self.machine)
            .bind(conversation)
            .bind(execution)
            .execute(&self.pool)
            .await
            .unwrap();
            Reservation {
                owner_id: self.owner,
                conversation_id: conversation,
                harness,
                input_command_id: command,
                execution_id: execution,
                execution_generation: 1,
                consent_revision: 1,
                provider: "openai".into(),
                account_binding: "account-a".into(),
                model: "gpt-6".into(),
            }
        }

        async fn reserve(
            &self,
            request: &Reservation,
            now: DateTime<Utc>,
        ) -> Result<Attempt, ReserveError> {
            let request = request.clone();
            crate::db::in_tx(&self.pool, move |conn| {
                Box::pin(async move { reserve_in_tx(conn, &request, now).await })
            })
            .await
        }

        async fn grant(
            &self,
            identity: &Identity,
            now: DateTime<Utc>,
        ) -> Result<GrantOutcome, GrantError> {
            let identity = identity.clone();
            crate::db::in_tx(&self.pool, move |conn| {
                Box::pin(async move { grant_in_tx(conn, &identity, now).await })
            })
            .await
        }

        async fn settle(
            &self,
            identity: &Identity,
            outcome: Outcome,
            usage: Usage,
            now: DateTime<Utc>,
        ) -> Result<Attempt, SettleError> {
            let identity = identity.clone();
            crate::db::in_tx(&self.pool, move |conn| {
                Box::pin(async move { settle_in_tx(conn, &identity, outcome, usage, now).await })
            })
            .await
        }

        async fn cancel(&self, locator: Locator) -> Result<CancelOutcome, AttemptError> {
            crate::db::in_tx(&self.pool, move |conn| {
                Box::pin(cancel_in_tx(conn, locator))
            })
            .await
        }

        async fn refuse(
            &self,
            locator: Locator,
            reason: RefusalReason,
        ) -> Result<RefuseOutcome, AttemptError> {
            crate::db::in_tx(&self.pool, move |conn| {
                Box::pin(refuse_in_tx(conn, locator, reason))
            })
            .await
        }

        async fn expire(
            &self,
            locator: Locator,
            now: DateTime<Utc>,
        ) -> Result<Attempt, AttemptError> {
            crate::db::in_tx(&self.pool, move |conn| {
                Box::pin(expire_in_tx(conn, locator, now))
            })
            .await
        }

        async fn read(&self, locator: Locator) -> Option<Attempt> {
            let mut conn = self.pool.acquire().await.unwrap();
            read_in_tx(&mut conn, locator).await.unwrap()
        }

        /// Один ход: бронь, выдача и заданный исход.
        async fn finished_turn(&self, outcome: Outcome, usage: Usage, now: DateTime<Utc>) {
            let request = self.reservation_for(self.next_command().await);
            let attempt = self.reserve(&request, now).await.unwrap();
            let identity = request.identity(attempt.id);
            let granted = self.grant(&identity, now).await.unwrap();
            assert!(
                matches!(granted, GrantOutcome::Granted(_)),
                "the turn must be granted: {granted:?}"
            );
            self.settle(&identity, outcome, usage, now).await.unwrap();
        }

        async fn failed_turn(&self, now: DateTime<Utc>) {
            self.finished_turn(Outcome::Error, Usage::UNKNOWN, now)
                .await;
        }

        async fn timed_out_turn(&self, now: DateTime<Utc>) {
            self.finished_turn(Outcome::Unknown, Usage::UNKNOWN, now)
                .await;
        }
    }

    async fn breaker(f: &Fixture) -> (i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        sqlx::query_as(
            "select failure_streak, last_failure_at, paused_until
               from suggestion_attempt_breakers
              where owner_id = $1 and harness = $2 and provider = 'openai'
                and account_binding = 'account-a'",
        )
        .bind(f.owner)
        .bind(f.harness.as_str())
        .fetch_optional(&f.pool)
        .await
        .unwrap()
        .unwrap_or((0, None, None))
    }

    async fn rows(f: &Fixture) -> i64 {
        sqlx::query_scalar("select count(*) from suggestion_attempts where conversation_id = $1")
            .bind(f.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap()
    }

    async fn set_consent(
        f: &Fixture,
        enabled: bool,
        expected_revision: i64,
    ) -> suggestion_consent::Consent {
        let owner = f.owner;
        let harness = f.harness;
        crate::db::in_tx(&f.pool, move |conn| {
            Box::pin(suggestion_consent::put_in_tx(
                conn,
                owner,
                harness,
                PutConsent {
                    enabled,
                    expected_revision,
                    notice_version: enabled.then_some(SUPPORTED_NOTICE_VERSION),
                },
            ))
        })
        .await
        .unwrap()
    }

    async fn racing_reserves(
        pool: &PgPool,
        request: Reservation,
        now: DateTime<Utc>,
    ) -> Vec<Result<Attempt, ReserveError>> {
        let barrier = Arc::new(Barrier::new(2));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            let request = request.clone();
            tasks.push(tokio::spawn(async move {
                let mut tx = crate::db::begin(&pool).await.unwrap();
                barrier.wait().await;
                match reserve_in_tx(&mut tx, &request, now).await {
                    Ok(attempt) => {
                        tx.commit().await.unwrap();
                        Ok(attempt)
                    }
                    Err(error) => {
                        tx.rollback().await.unwrap();
                        Err(error)
                    }
                }
            }));
        }
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.unwrap());
        }
        results
    }

    async fn racing_grants(
        pool: &PgPool,
        identity: Identity,
        now: DateTime<Utc>,
    ) -> Vec<Result<GrantOutcome, GrantError>> {
        let barrier = Arc::new(Barrier::new(2));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            let identity = identity.clone();
            tasks.push(tokio::spawn(async move {
                let mut tx = crate::db::begin(&pool).await.unwrap();
                barrier.wait().await;
                match grant_in_tx(&mut tx, &identity, now).await {
                    Ok(outcome) => {
                        tx.commit().await.unwrap();
                        Ok(outcome)
                    }
                    Err(error) => {
                        tx.rollback().await.unwrap();
                        Err(error)
                    }
                }
            }));
        }
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.unwrap());
        }
        results
    }

    #[tokio::test]
    async fn reserve_requires_the_exact_owner_conversation_and_turn() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let now = at(0);

        let mut wrong = request.clone();
        wrong.owner_id = Uuid::now_v7();
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::UnknownConversation)
        ));

        let mut wrong = request.clone();
        wrong.harness = Harness::Codex;
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::HarnessMismatch)
        ));

        let mut wrong = request.clone();
        wrong.input_command_id = Uuid::now_v7();
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::UnknownCommand)
        ));

        let other = fixture(&pool, Harness::Pi).await;
        let mut wrong = request.clone();
        wrong.input_command_id = other.command;
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::CommandNotOfConversation)
        ));

        let interrupt = Uuid::now_v7();
        sqlx::query(
            "insert into commands
                 (id, machine_id, conversation_id, execution_id, execution_generation,
                  kind, payload, delivery_state)
             values ($1, $2, $3, $4, 1, 'interrupt', '{}', 'completed')",
        )
        .bind(interrupt)
        .bind(f.machine)
        .bind(f.conversation)
        .bind(f.execution)
        .execute(&pool)
        .await
        .unwrap();
        let mut wrong = request.clone();
        wrong.input_command_id = interrupt;
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::CommandNotOrdinary)
        ));

        let mut wrong = request.clone();
        wrong.execution_generation = 2;
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::ExecutionMismatch)
        ));

        let mut wrong = request.clone();
        wrong.execution_id = Uuid::now_v7();
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::ExecutionMismatch)
        ));

        let mut wrong = request.clone();
        wrong.execution_generation = 0;
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::InvalidGeneration)
        ));

        let mut wrong = request.clone();
        wrong.provider = String::new();
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::InvalidBinding)
        ));

        let mut wrong = request.clone();
        wrong.model = "x".repeat(MAX_IDENTIFIER_CHARS + 1);
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::InvalidBinding)
        ));

        let mut wrong = request.clone();
        wrong.account_binding = "bad\naccount".into();
        assert!(matches!(
            f.reserve(&wrong, now).await,
            Err(ReserveError::InvalidBinding)
        ));

        assert_eq!(rows(&f).await, 0, "a rejected reserve writes nothing");
        assert!(f.reserve(&request, now).await.is_ok());
    }

    #[tokio::test]
    async fn reserve_needs_enabled_current_consent() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;

        let mut stale = f.reservation();
        stale.consent_revision = 2;
        assert!(matches!(
            f.reserve(&stale, at(0)).await,
            Err(ReserveError::ConsentChanged)
        ));

        set_consent(&f, false, 1).await;
        assert!(matches!(
            f.reserve(&f.reservation(), at(1)).await,
            Err(ReserveError::ConsentChanged)
        ));

        // Выключение и повторное включение дают новую ревизию: старая бронь не оживает.
        let enabled = set_consent(&f, true, 2).await;
        assert_eq!(enabled.revision, 3);
        let mut old = f.reservation();
        old.consent_revision = 1;
        assert!(matches!(
            f.reserve(&old, at(2)).await,
            Err(ReserveError::ConsentChanged)
        ));

        let missing = fixture(&pool, Harness::Codex).await;
        sqlx::query("delete from suggestion_consent where owner_id = $1")
            .bind(missing.owner)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            missing.reserve(&missing.reservation(), at(3)).await,
            Err(ReserveError::ConsentChanged)
        ));
    }

    #[tokio::test]
    async fn first_reserve_is_single_and_replay_is_refused() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let first = f.reserve(&request, at(0)).await.unwrap();
        assert_eq!(first.state, State::Reserved);
        assert_eq!(first.owner_id, f.owner);
        assert_eq!(first.conversation_id, f.conversation);
        assert_eq!(first.harness, Harness::Pi);
        assert_eq!(first.input_command_id, f.command);
        assert_eq!(first.execution_id, f.execution);
        assert_eq!(first.execution_generation, 1);
        assert_eq!(first.consent_revision, 1);
        assert_eq!(first.expires_at, at(0) + RESERVATION_TTL);
        assert_eq!(first.reserved_at, at(0));
        assert_eq!(first.granted_at, None);
        assert_eq!(first.settled_at, None);
        assert_eq!(first.refusal_reason, None);
        assert!(first.usage.is_unknown());

        assert!(matches!(
            f.reserve(&request, at(1)).await,
            Err(ReserveError::AlreadyAttempted)
        ));
        assert_eq!(rows(&f).await, 1, "one turn has exactly one tombstone");
    }

    #[tokio::test]
    async fn concurrent_first_reserves_have_one_winner() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let results = racing_reserves(&f.pool, f.reservation(), at(0)).await;
        let winners = results.iter().filter(|result| result.is_ok()).count();
        let refused = results
            .iter()
            .filter(|result| {
                matches!(
                    result,
                    Err(ReserveError::AlreadyAttempted | ReserveError::Busy)
                )
            })
            .count();
        assert_eq!(
            (winners, refused),
            (1, 1),
            "two devices reserving one turn: {results:?}"
        );
        assert_eq!(rows(&f).await, 1);
    }

    #[tokio::test]
    async fn one_live_attempt_per_account_across_devices_and_cli() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let first = f.reserve(&f.reservation(), at(0)).await.unwrap();
        let codex = f.turn(Harness::Codex).await;
        assert!(matches!(
            f.reserve(&codex, at(1)).await,
            Err(ReserveError::Busy)
        ));

        let identity = f.reservation().identity(first.id);
        let granted = f.grant(&identity, at(1)).await.unwrap();
        assert!(matches!(granted, GrantOutcome::Granted(_)));
        f.settle(&identity, Outcome::Success, Usage::UNKNOWN, at(2))
            .await
            .unwrap();
        let codex_attempt = f.reserve(&codex, at(3)).await.unwrap();
        // Другой ход получает собственный серверный идентификатор, а не идентификатор клиента.
        assert_ne!(codex_attempt.id, first.id);

        let other = fixture(&pool, Harness::Pi).await;
        other.reserve(&other.reservation(), at(0)).await.unwrap();
        let next = other.reservation_for(other.next_command().await);
        assert!(matches!(
            other.reserve(&next, at(0)).await,
            Err(ReserveError::Busy)
        ));
        assert!(
            other
                .reserve(&next, at(RESERVATION_TTL.num_minutes()))
                .await
                .is_ok(),
            "an expired reservation is no longer live"
        );
    }

    #[tokio::test]
    async fn grant_opens_the_reservation_exactly_once() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);

        for wrong in [
            Identity {
                model: "other".into(),
                ..identity.clone()
            },
            Identity {
                execution_id: Uuid::now_v7(),
                ..identity.clone()
            },
            Identity {
                owner_id: Uuid::now_v7(),
                ..identity.clone()
            },
            Identity {
                input_command_id: Uuid::now_v7(),
                ..identity.clone()
            },
            Identity {
                attempt_id: Uuid::now_v7(),
                ..identity.clone()
            },
        ] {
            assert!(
                matches!(
                    f.grant(&wrong, at(1)).await,
                    Err(GrantError::IdentityMismatch | GrantError::NotFound)
                ),
                "a foreign identity must not grant"
            );
        }
        assert_eq!(
            f.read(attempt.locator()).await.unwrap().state,
            State::Reserved
        );

        let granted = f.grant(&identity, at(1)).await.unwrap();
        let GrantOutcome::Granted(row) = granted else {
            panic!("the reservation must be granted: {granted:?}")
        };
        assert_eq!(row.state, State::Granted);
        assert_eq!(row.granted_at, Some(at(1)));
        assert_eq!(row.expires_at, at(1) + GRANT_TTL);
        assert!(matches!(
            f.grant(&identity, at(2)).await,
            Err(GrantError::NotReserved)
        ));
    }

    #[tokio::test]
    async fn concurrent_grants_have_one_winner() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let results = racing_grants(&f.pool, request.identity(attempt.id), at(1)).await;
        let granted = results
            .iter()
            .filter(|result| matches!(result, Ok(GrantOutcome::Granted(_))))
            .count();
        let not_reserved = results
            .iter()
            .filter(|result| matches!(result, Err(GrantError::NotReserved)))
            .count();
        assert_eq!(
            (granted, not_reserved),
            (1, 1),
            "one attempt has exactly one grant: {results:?}"
        );
    }

    #[tokio::test]
    async fn cancel_before_grant_is_terminal_and_replay_is_refused() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let locator = attempt.locator();

        match f.cancel(locator).await.unwrap() {
            CancelOutcome::Cancelled(row) => assert_eq!(row.state, State::Cancelled),
            other => panic!("cancel must win before grant: {other:?}"),
        }
        match f.cancel(locator).await.unwrap() {
            CancelOutcome::Cancelled(row) => assert_eq!(row.state, State::Cancelled),
            other => panic!("cancel is idempotent: {other:?}"),
        }
        assert!(matches!(
            f.grant(&request.identity(attempt.id), at(1)).await,
            Err(GrantError::NotReserved)
        ));
        assert!(matches!(
            f.settle(
                &request.identity(attempt.id),
                Outcome::Success,
                Usage::UNKNOWN,
                at(2)
            )
            .await,
            Err(SettleError::NotGranted)
        ));
        assert!(matches!(
            f.reserve(&request, at(3)).await,
            Err(ReserveError::AlreadyAttempted)
        ));
    }

    #[tokio::test]
    async fn cancel_after_grant_does_not_release_and_usage_still_settles() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        f.grant(&identity, at(1)).await.unwrap();

        match f.cancel(attempt.locator()).await.unwrap() {
            CancelOutcome::TooLate(row) => assert_eq!(row.state, State::Granted),
            other => panic!("granted attempt cannot be cancelled: {other:?}"),
        }
        let usage = Usage {
            input_tokens: Some(12),
            output_tokens: Some(7),
            cache_read_tokens: Some(3),
            cache_write_tokens: Some(0),
        };
        let settled = f
            .settle(&identity, Outcome::Success, usage, at(2))
            .await
            .unwrap();
        assert_eq!(settled.state, State::Success);
        assert_eq!(settled.usage, usage);
        let again = f
            .settle(&identity, Outcome::Success, Usage::UNKNOWN, at(3))
            .await
            .unwrap();
        assert_eq!(again.usage, usage, "a repeat must not reset counters");
        assert_eq!((breaker(&f).await).0, 0, "success resets the streak");
    }

    #[tokio::test]
    async fn grant_and_cancel_race_has_one_terminal_winner() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        let locator = attempt.locator();
        let barrier = Arc::new(Barrier::new(2));

        let grant_task = {
            let pool = f.pool.clone();
            let identity = identity.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                let mut tx = crate::db::begin(&pool).await.unwrap();
                barrier.wait().await;
                let outcome = grant_in_tx(&mut tx, &identity, at(1)).await;
                match outcome {
                    Ok(outcome) => {
                        tx.commit().await.unwrap();
                        Ok(outcome)
                    }
                    Err(error) => {
                        tx.rollback().await.unwrap();
                        Err(error)
                    }
                }
            })
        };
        let cancel_task = {
            let pool = f.pool.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                let mut tx = crate::db::begin(&pool).await.unwrap();
                barrier.wait().await;
                let outcome = cancel_in_tx(&mut tx, locator).await;
                match outcome {
                    Ok(outcome) => {
                        tx.commit().await.unwrap();
                        Ok(outcome)
                    }
                    Err(error) => {
                        tx.rollback().await.unwrap();
                        Err(error)
                    }
                }
            })
        };
        let grant_result = grant_task.await.unwrap();
        let cancel_result = cancel_task.await.unwrap();
        let stored = f.read(locator).await.unwrap();
        match (grant_result, cancel_result) {
            (Ok(GrantOutcome::Granted(_)), Ok(CancelOutcome::TooLate(_))) => {
                assert_eq!(stored.state, State::Granted);
            }
            (Err(GrantError::NotReserved), Ok(CancelOutcome::Cancelled(_))) => {
                assert_eq!(stored.state, State::Cancelled);
            }
            other => panic!("the race must have one consistent winner: {other:?}"),
        }
    }

    #[tokio::test]
    async fn grant_refuses_changed_consent_and_old_attempt_never_revives() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        let disabled = set_consent(&f, false, 1).await;
        assert_eq!(disabled.revision, 2);

        let refused = f.grant(&identity, at(1)).await.unwrap();
        let GrantOutcome::Refused(row) = refused else {
            panic!("changed consent must refuse the grant: {refused:?}")
        };
        assert_eq!(row.state, State::Refused);
        assert_eq!(row.refusal_reason, Some(RefusalReason::ConsentChanged));

        let enabled = set_consent(&f, true, 2).await;
        assert_eq!(enabled.revision, 3);
        assert!(matches!(
            f.grant(&identity, at(2)).await,
            Err(GrantError::NotReserved)
        ));
        let mut retry = request.clone();
        retry.consent_revision = 3;
        assert!(matches!(
            f.reserve(&retry, at(3)).await,
            Err(ReserveError::AlreadyAttempted)
        ));
        assert_eq!(
            (breaker(&f).await).0,
            0,
            "a consent refusal is not a generation failure"
        );
        let consent =
            suggestion_consent::read(&mut f.pool.acquire().await.unwrap(), f.owner, f.harness)
                .await
                .unwrap();
        assert!(consent.enabled);
        assert_eq!(consent.revision, 3);
        assert_eq!(consent.notice_version, Some(SUPPORTED_NOTICE_VERSION));
    }

    #[tokio::test]
    async fn expired_reservation_never_grants_and_stays_terminal() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        let deadline = at(0) + RESERVATION_TTL;

        let refused = f.grant(&identity, deadline).await.unwrap();
        let GrantOutcome::Refused(row) = refused else {
            panic!("an expired reservation must refuse: {refused:?}")
        };
        assert_eq!(row.state, State::Refused);
        assert_eq!(row.refusal_reason, Some(RefusalReason::Expired));
        assert_eq!(row.granted_at, None);
        assert!(matches!(
            f.grant(&identity, deadline + TimeDelta::seconds(1)).await,
            Err(GrantError::NotReserved)
        ));
        assert!(matches!(
            f.reserve(&request, deadline + TimeDelta::seconds(1)).await,
            Err(ReserveError::AlreadyAttempted)
        ));
        assert_eq!((breaker(&f).await).0, 0, "no grant means no failure");
    }

    #[tokio::test]
    async fn settlement_before_grant_is_refused() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        assert!(matches!(
            f.settle(&identity, Outcome::Success, Usage::UNKNOWN, at(1))
                .await,
            Err(SettleError::NotGranted)
        ));
        assert_eq!(
            f.read(attempt.locator()).await.unwrap().state,
            State::Reserved
        );

        let other = f.reservation_for(f.next_command().await);
        let other_attempt = f.reserve(&other, at(2)).await.unwrap();
        f.refuse(other_attempt.locator(), RefusalReason::Ineligible)
            .await
            .unwrap();
        assert!(matches!(
            f.settle(
                &other.identity(other_attempt.id),
                Outcome::Success,
                Usage::UNKNOWN,
                at(3)
            )
            .await,
            Err(SettleError::NotGranted)
        ));
    }

    #[tokio::test]
    async fn known_usage_is_recorded_once_for_discarded_output() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        f.grant(&identity, at(1)).await.unwrap();

        let usage = Usage {
            input_tokens: Some(21),
            output_tokens: Some(8),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(2),
        };
        let settled = f
            .settle(&identity, Outcome::Error, usage, at(2))
            .await
            .unwrap();
        assert_eq!(settled.state, State::Error);
        assert_eq!(settled.usage, usage, "discarded output still spends");
        assert_eq!(settled.refusal_reason, None);

        let duplicate = f
            .settle(
                &identity,
                Outcome::Error,
                Usage {
                    input_tokens: Some(999),
                    ..Usage::UNKNOWN
                },
                at(3),
            )
            .await
            .unwrap();
        assert_eq!(duplicate.usage, usage, "a repeat must not overwrite");
        assert_eq!((breaker(&f).await).0, 1, "one failed attempt, one failure");
        assert!(
            matches!(
                f.reserve(&request, at(4)).await,
                Err(ReserveError::AlreadyAttempted)
            ),
            "a failed turn cannot be attempted again"
        );
    }

    #[tokio::test]
    async fn unknown_does_not_invent_zero_and_upgrades_once() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        f.grant(&identity, at(1)).await.unwrap();

        let unknown = f
            .settle(&identity, Outcome::Unknown, Usage::UNKNOWN, at(2))
            .await
            .unwrap();
        assert_eq!(unknown.state, State::Unknown);
        assert!(unknown.usage.is_unknown(), "unknown is not zero");
        assert!(unknown.is_settled());

        let usage = Usage {
            input_tokens: Some(11),
            output_tokens: Some(4),
            cache_read_tokens: None,
            cache_write_tokens: None,
        };
        let upgraded = f
            .settle(&identity, Outcome::Success, usage, at(3))
            .await
            .unwrap();
        assert_eq!(upgraded.state, State::Success);
        assert_eq!(upgraded.usage, usage);
        assert_eq!(upgraded.settled_at, Some(at(3)));
        assert_eq!((breaker(&f).await).0, 0, "a late success resets the streak");

        let again = f
            .settle(
                &identity,
                Outcome::Error,
                Usage {
                    input_tokens: Some(77),
                    ..Usage::UNKNOWN
                },
                at(4),
            )
            .await
            .unwrap();
        assert_eq!(again.state, State::Success);
        assert_eq!(again.usage, usage, "only one upgrade is allowed");
    }

    #[tokio::test]
    async fn expired_grant_settles_unknown_once_and_late_receipt_upgrades() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        let granted = f.grant(&identity, at(1)).await.unwrap();
        let GrantOutcome::Granted(row) = granted else {
            panic!("the reservation must be granted: {granted:?}")
        };
        let deadline = row.expires_at;

        let expired = f.expire(attempt.locator(), deadline).await.unwrap();
        assert_eq!(expired.state, State::Unknown);
        assert_eq!(expired.settled_at, Some(deadline));
        assert!(expired.usage.is_unknown());
        assert_eq!((breaker(&f).await).0, 1, "a timed-out grant counts");

        let again = f
            .expire(attempt.locator(), deadline + TimeDelta::seconds(1))
            .await
            .unwrap();
        assert_eq!(again, expired, "expiry is idempotent and not recounted");

        let usage = Usage {
            input_tokens: Some(15),
            output_tokens: Some(6),
            cache_read_tokens: Some(1),
            cache_write_tokens: None,
        };
        let upgraded = f
            .settle(
                &identity,
                Outcome::Success,
                usage,
                deadline + TimeDelta::seconds(2),
            )
            .await
            .unwrap();
        assert_eq!(upgraded.state, State::Success);
        assert_eq!(upgraded.usage, usage);
        assert_eq!(
            (breaker(&f).await).0,
            0,
            "the late success resets the streak"
        );
    }

    #[tokio::test]
    async fn late_success_on_an_expired_grant_is_unknown_then_known() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        let granted = f.grant(&identity, at(1)).await.unwrap();
        let GrantOutcome::Granted(row) = granted else {
            panic!("the reservation must be granted: {granted:?}")
        };
        let usage = Usage {
            input_tokens: Some(9),
            output_tokens: Some(2),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
        };
        let settled = f
            .settle(
                &identity,
                Outcome::Success,
                usage,
                row.expires_at + TimeDelta::seconds(1),
            )
            .await
            .unwrap();
        assert_eq!(settled.state, State::Success);
        assert_eq!(settled.usage, usage);
        assert_eq!(
            (breaker(&f).await).0,
            0,
            "the attempt ends as one success, not a lasting failure"
        );
    }

    #[tokio::test]
    async fn usage_must_be_bounded_and_absent_for_unknown() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        let identity = request.identity(attempt.id);
        f.grant(&identity, at(1)).await.unwrap();

        for usage in [
            Usage {
                input_tokens: Some(-1),
                ..Usage::UNKNOWN
            },
            Usage {
                output_tokens: Some(MAX_TOKENS + 1),
                ..Usage::UNKNOWN
            },
        ] {
            assert!(matches!(
                f.settle(&identity, Outcome::Success, usage, at(2)).await,
                Err(SettleError::InvalidUsage)
            ));
        }
        assert!(matches!(
            f.settle(
                &identity,
                Outcome::Unknown,
                Usage {
                    input_tokens: Some(1),
                    ..Usage::UNKNOWN
                },
                at(3)
            )
            .await,
            Err(SettleError::InvalidUsage)
        ));
        let stored = f.read(attempt.locator()).await.unwrap();
        assert_eq!(
            stored.state,
            State::Granted,
            "invalid usage changes nothing"
        );
        assert!(stored.usage.is_unknown());

        let zero = Usage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
        };
        let settled = f
            .settle(&identity, Outcome::Success, zero, at(4))
            .await
            .unwrap();
        assert_eq!(settled.usage, zero, "known zero stays zero");
    }

    #[tokio::test]
    async fn breaker_pauses_after_three_failures_within_thirty_minutes() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        f.failed_turn(at(0)).await;
        f.failed_turn(at(10)).await;
        f.failed_turn(at(20)).await;
        let (streak, last, paused) = breaker(&f).await;
        assert_eq!((streak, last), (BREAKER_FAILURES, Some(at(20))));
        assert_eq!(paused, Some(at(20) + BREAKER_PAUSE));

        let blocked = f.reservation_for(f.next_command().await);
        assert!(matches!(
            f.reserve(&blocked, at(21)).await,
            Err(ReserveError::Paused)
        ));
        // Ровно на границе пауза уже не держит.
        assert!(
            f.reserve(&blocked, at(50)).await.is_ok(),
            "the pause ends at its deadline"
        );
    }

    #[tokio::test]
    async fn breaker_window_resets_and_success_resets_the_streak() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        f.failed_turn(at(0)).await;
        f.failed_turn(at(31)).await;
        f.failed_turn(at(62)).await;
        let (streak, last, paused) = breaker(&f).await;
        assert_eq!(
            (streak, last, paused),
            (1, Some(at(62)), None),
            "failures more than 30 minutes apart start a new series"
        );

        f.failed_turn(at(70)).await;
        f.finished_turn(Outcome::Success, Usage::UNKNOWN, at(80))
            .await;
        assert_eq!((breaker(&f).await).0, 0, "success resets the series");
        f.failed_turn(at(90)).await;
        f.failed_turn(at(100)).await;
        assert_eq!((breaker(&f).await).0, 2);
        assert!(
            f.reserve(&f.reservation_for(f.next_command().await), at(101))
                .await
                .is_ok(),
            "two failures do not pause"
        );
    }

    #[tokio::test]
    async fn breaker_counts_timed_out_but_not_cancelled_or_refused() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;

        for minute in 0..3 {
            let request = f.reservation_for(f.next_command().await);
            let attempt = f.reserve(&request, at(minute)).await.unwrap();
            f.cancel(attempt.locator()).await.unwrap();
        }
        for minute in 3..6 {
            let request = f.reservation_for(f.next_command().await);
            let attempt = f.reserve(&request, at(minute)).await.unwrap();
            f.refuse(attempt.locator(), RefusalReason::Ineligible)
                .await
                .unwrap();
        }
        assert_eq!(
            breaker(&f).await,
            (0, None, None),
            "owner cancel and local refusal are not generation failures"
        );

        for minute in 10..13 {
            f.timed_out_turn(at(minute)).await;
        }
        let (streak, _, paused) = breaker(&f).await;
        assert_eq!(streak, BREAKER_FAILURES);
        assert!(paused.is_some(), "a timed-out granted attempt counts");
    }

    #[tokio::test]
    async fn breaker_is_scoped_by_account() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        f.failed_turn(at(0)).await;
        f.failed_turn(at(1)).await;
        f.failed_turn(at(2)).await;
        let mut other = f.turn(Harness::Codex).await;
        other.account_binding = "account-b".into();
        assert!(
            f.reserve(&other, at(3)).await.is_ok(),
            "a pause on one account must not pause another"
        );
    }

    #[tokio::test]
    async fn deleting_the_conversation_removes_the_attempt_without_blocking_purge() {
        let pool = crate::testkit::db().await;
        let f = fixture(&pool, Harness::Pi).await;
        let request = f.reservation();
        let attempt = f.reserve(&request, at(0)).await.unwrap();
        f.grant(&request.identity(attempt.id), at(1)).await.unwrap();

        let mut tx = crate::db::begin(&f.pool).await.unwrap();
        // Порядок строк как в deletion::purge_rows: команды, исполнение, разговор.
        sqlx::query("delete from commands where conversation_id = $1")
            .bind(f.conversation)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("delete from executions where conversation_id = $1")
            .bind(f.conversation)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("delete from conversations where id = $1")
            .bind(f.conversation)
            .execute(&mut *tx)
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar(
            "select count(*) from suggestion_attempts where conversation_id = $1",
        )
        .bind(f.conversation)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(left, 0, "the deletion cascade removes the attempt");
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn the_store_has_no_free_text_columns() {
        let pool = crate::testkit::db().await;
        let columns: Vec<String> = sqlx::query_scalar(
            "select column_name::text from information_schema.columns
              where table_schema = current_schema() and table_name = 'suggestion_attempts'
                and data_type in ('text', 'character varying')
              order by column_name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            columns,
            [
                "account_binding",
                "harness",
                "model",
                "provider",
                "refusal_reason",
                "state"
            ],
            "the attempt row has no prompt, draft, path or error text"
        );
    }
}
