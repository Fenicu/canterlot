//! Правила лимитов подписки (pilot.md §8) поверх хранения `limits`: удержания «кранча»,
//! недельный резерв, пробуждение после подтверждённого сброса, переопределение владельцем и опрос.

use std::{fmt, time::Duration};

use canterlot_proto::{
    harness,
    worker::v1::{ControlDown, LimitReached, PollLimits, control_down},
};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, types::Json};
use uuid::Uuid;

use crate::{
    blocks::ExecutionRef,
    config::LimitsConfig,
    delivery::{ContentBlock, LockedQueue, SubmitError, SubmitInput, submit_input_in_tx},
    dispatcher::Dispatcher,
    events::{self, NewEvent, Scope},
    executions, idempotency,
    limits::{self, DataConfidence, Window},
    model::{ExecutionState, HoldReason, PauseReason},
    scheduler::ClaimedJob,
    session::{Availability, CAPABILITY_PILOT_V1, Registry},
    subscription_registry,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitReachedEffect {
    Paused,
    /// Факт учётной записи, которой у харнесса разговора уже нет: очередь не тронута.
    Stale,
    Held {
        wake_job: Uuid,
        wake_at: DateTime<Utc>,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct WeeklyEffect {
    pub entered: Vec<Uuid>,
    pub left: Vec<Uuid>,
    pub woken: Vec<Uuid>,
    pub withdrawn: Vec<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpendOutcome {
    Continued,
    AlreadyContinued,
    NotHeld,
}

/// Итог одноразового «Продолжить при сбросе».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeAtResetOutcome {
    Armed,
    AlreadyArmed,
}

/// Итог отказа от одноразового продолжения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CancelResumeOutcome {
    Cancelled,
    NotPending,
}

pub enum CrunchError {
    NotFound,
    /// Пауза лимита, к которой относится действие, уже сменилась.
    InvalidState,
    /// Пробуждение, которое просили отменить, уже не ждёт.
    NotPending,
    IdempotencyConflict,
    Db(sqlx::Error),
}
impl fmt::Debug for CrunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("NotFound"),
            Self::InvalidState => f.write_str("InvalidState"),
            Self::NotPending => f.write_str("NotPending"),
            Self::IdempotencyConflict => f.write_str("IdempotencyConflict"),
            Self::Db(e) => f
                .debug_tuple("Db")
                .field(&crate::dberr::describe(e))
                .finish(),
        }
    }
}
impl fmt::Display for CrunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}
impl std::error::Error for CrunchError {}
impl From<sqlx::Error> for CrunchError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}
impl From<idempotency::IdempotencyConflict> for CrunchError {
    fn from(_: idempotency::IdempotencyConflict) -> Self {
        Self::IdempotencyConflict
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobOutcome {
    Done(Value),
    Retry { at: DateTime<Utc>, poll: bool },
    Cancelled(&'static str),
}

type Time = Option<DateTime<Utc>>;
/// Показание окна: загрузка, сброс, время наблюдения.
type Reading = (Option<i32>, Time, Time);

fn delta(d: Duration) -> Result<TimeDelta, sqlx::Error> {
    TimeDelta::from_std(d).map_err(|_| sqlx::Error::InvalidArgument("duration out of range".into()))
}
fn millis(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(at.timestamp_millis()).unwrap_or(at)
}
fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}
/// Ключ удержания по окну. Для `owner` он прежний, байт в байт, поэтому ожидающие
/// пробуждения и сохранённые удержания переживают обновление; другая учётная запись
/// получает суффикс `@{account}` у провайдера.
pub(crate) fn quota_key(provider: &str, account: &str, window: &str) -> String {
    if account == canterlot_proto::limits::OWNER_ACCOUNT {
        format!("quota:{provider}:{window}")
    } else {
        format!("quota:{provider}@{account}:{window}")
    }
}
pub(crate) fn weekly_key(provider: &str, account: &str) -> String {
    if account == canterlot_proto::limits::OWNER_ACCOUNT {
        format!("weekly:{provider}")
    } else {
        format!("weekly:{provider}@{account}")
    }
}
/// Нагрузка заданий `limit_check` и `limit_rule`: у `owner` без ключа `account`, как раньше.
fn provider_payload(provider: &str, account: &str) -> Value {
    if account == canterlot_proto::limits::OWNER_ACCOUNT {
        json!({"provider": provider})
    } else {
        json!({"provider": provider, "account": account})
    }
}
/// Разговоры владельца провайдера с этой учётной записью: харнесс из списка и метка
/// харнесса на машине разговора (нет строки каталога — `owner`).
macro_rules! conversations_of_account {
    ($tail:literal) => {
        concat!(
            "select c.id from conversations c join queue_state q on q.conversation_id=c.id left join machine_harnesses mh on mh.machine_id=c.machine_id and mh.harness=c.harness where c.owner_id=$1 and c.harness=any($2) and coalesce(mh.account,'owner')=$3 ",
            $tail
        )
    };
}
fn window_from_wire(value: &str) -> Option<Window> {
    match value {
        "five_hour" => Some(Window::FiveHour),
        "weekly" => Some(Window::Weekly),
        "monthly" => Some(Window::Monthly),
        "weekly_fable" => Some(Window::WeeklyFable),
        _ => None,
    }
}
fn is_quota(hold: &HoldReason, provider: &str, account: &str, window: &str) -> bool {
    matches!(hold, HoldReason::QuotaExhausted { provider: p, account: a, window: w, .. } if p == provider && a == account && w == window)
}
fn is_weekly(hold: &HoldReason, provider: &str, account: &str) -> bool {
    matches!(hold, HoldReason::WeeklyReserve { provider: p, account: a, .. } if p == provider && a == account)
}
fn floor(config: &LimitsConfig, provider: &str) -> Duration {
    config
        .poll_floor
        .get(provider)
        .copied()
        .unwrap_or(config.poll_min_interval)
}

/// Пауза до следующей проверки пробуждения: элементы `verify_backoff`, последний повторяется.
pub fn verify_delay(config: &LimitsConfig, attempt: i32) -> Duration {
    let attempt = usize::try_from(attempt).unwrap_or(0);
    config
        .verify_backoff
        .get(attempt)
        .or(config.verify_backoff.last())
        .copied()
        .unwrap_or(config.poll_min_interval)
}

/// Минимальный интервал опроса для запуска с номером `attempt`: пока идут шаги `verify_backoff`,
/// действует `poll_min_interval`, после них - `poll_floor` провайдера.
pub fn poll_interval(config: &LimitsConfig, provider: &str, attempt: i32) -> Duration {
    if usize::try_from(attempt).unwrap_or(0) <= config.verify_backoff.len() {
        config.poll_min_interval
    } else {
        floor(config, provider)
    }
}

/// Очередь получателя удерживается лимитом провайдера: до какого времени не отдавать
/// уведомление. `None` — удержания нет, уведомление идёт сразу.
///
/// Ждём того же срока, что и пробуждение «кранча»: `run_at` уже включает `reset_grace`
/// и сдвигается повторами самой проверки. Если задания пробуждения нет (недельный резерв),
/// берём срок из удержания; срок в прошлом повторяем через обычную паузу планировщика.
pub async fn notification_hold_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    now: DateTime<Utc>,
    grace: Duration,
    retry_delay: Duration,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let holds: Option<Json<Vec<HoldReason>>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(Json(holds)) = holds else {
        return Ok(None);
    };
    let mut earliest: Option<DateTime<Utc>> = None;
    let mut held = false;
    for hold in &holds {
        match hold {
            HoldReason::QuotaExhausted { wake_at, .. } => {
                held = true;
                earliest = Some(earliest.map_or(*wake_at, |at| at.min(*wake_at)));
            }
            HoldReason::WeeklyReserve {
                resets_at: Some(at),
                ..
            } => {
                held = true;
                earliest = Some(earliest.map_or(*at, |prev| prev.min(*at)));
            }
            HoldReason::WeeklyReserve {
                resets_at: None, ..
            } => held = true,
            _ => {}
        }
    }
    if !held {
        return Ok(None);
    }
    let grace = delta(grace)?;
    let legacy = earliest.map(|at| at + grace);
    let pending: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select min(run_at) from scheduled_jobs
         where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    let retry_at = now + delta(retry_delay)?;
    Ok(Some(match pending {
        Some(at) if at > now => at,
        _ => legacy.unwrap_or(retry_at).max(retry_at),
    }))
}

/// Удержание снято раньше срока: отложенные уведомления получателя больше не ждут.
/// Срок задания равен сроку удержания, поэтому все события и заметки получают срок
/// «сейчас»; порядок внутри одного срока задаёт `id` (uuid v7, порядок создания).
pub async fn release_held_notifications_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update scheduled_jobs set run_at=$2,updated_at=clock_timestamp()
         where conversation_id=$1 and kind='session_task' and state='pending'
           and run_at>$2 and payload->>'action' in ('event','note')",
    )
    .bind(conversation_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

async fn append(
    conn: &mut PgConnection,
    id: Uuid,
    kind: &'static str,
    execution_id: Option<Uuid>,
    payload: Value,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation { id },
            kind,
            conversation_id: Some(id),
            execution_id,
            payload,
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

/// Ставит или переносит ожидающее пробуждение. Задание, захваченное планировщиком, пропускается:
/// обработчик перечитает удержание под блокировкой очереди.
async fn schedule_wake(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    hold_key: &str,
    run_at: DateTime<Utc>,
    payload: &Value,
    reschedule: bool,
) -> Result<Uuid, sqlx::Error> {
    let pending: Option<Uuid> = sqlx::query_scalar("select id from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending' and payload->>'hold_key'=$2 for update skip locked")
        .bind(conversation_id).bind(hold_key).fetch_optional(&mut *conn).await?;
    if let Some(id) = pending {
        if reschedule {
            sqlx::query("update scheduled_jobs set run_at=$2,attempts=0,failures=0,payload=$3,updated_at=clock_timestamp() where id=$1")
                .bind(id).bind(run_at).bind(payload).execute(&mut *conn).await?;
        }
        return Ok(id);
    }
    let inserted: Option<Uuid> = sqlx::query_scalar("insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload) select $1,'wake',$2,$3,$4,$5 where not exists(select 1 from scheduled_jobs where conversation_id=$3 and kind='wake' and state='pending' and payload->>'hold_key'=$6) on conflict do nothing returning id")
        .bind(Uuid::now_v7()).bind(owner_id).bind(conversation_id).bind(run_at).bind(payload).bind(hold_key)
        .fetch_optional(&mut *conn).await?;
    match inserted {
        Some(id) => Ok(id),
        None => sqlx::query_scalar("select id from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending' and payload->>'hold_key'=$2")
            .bind(conversation_id).bind(hold_key).fetch_one(&mut *conn).await,
    }
}

/// Ветка «кранча» `limits::on_limit_reached_in_tx`: идущий ход и процесс не трогаются.
/// `unmetered` — сессия на модели вне подписки харнесса: своя короткая пауза с повтором.
#[allow(clippy::too_many_arguments)]
pub async fn hold_quota_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    run: &ExecutionRef,
    fact: &LimitReached,
    unmetered: bool,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<LimitReachedEffect, sqlx::Error> {
    let window = Window::from_proto(fact.window)?;
    let provider = fact.provider.as_str();
    let account = canterlot_proto::limits::account_or_owner(&fact.account);
    limits::lock_provider(conn, provider, account).await?;
    let mut queue: LockedQueue = sqlx::query_as("select q.* from queue_state q join conversations c on c.id=q.conversation_id join executions e on e.conversation_id=c.id where e.id=$1 and c.id=$2 and c.machine_id=$3 for update of q")
        .bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_one(&mut *conn).await?;
    let resets_at = match limits::timestamp(fact.resets_at_ms)? {
        Some(at) => Some(at),
        None => subscription_reset_in_tx(conn, run.conversation_id, account, window, now).await?,
    };
    let input_command = if fact.input_command_id.is_empty() {
        None
    } else {
        Some(
            Uuid::parse_str(&fact.input_command_id)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        )
    };
    let owner_stopped: bool = sqlx::query_scalar("select owner_stop_requested or (owner_stop_input_seq is not null and ($2::uuid is null or coalesce((select input_seq from inputs where command_id=$2 and conversation_id=$3),0)<=owner_stop_input_seq)) from executions where id=$1")
        .bind(run.execution_id).bind(input_command).bind(run.conversation_id).fetch_one(&mut *conn).await?;
    let pending = !owner_stopped && !queue.pause_reasons.0.contains(&PauseReason::UserStop);
    let effect = hold_quota_core_in_tx(
        conn,
        owner_id,
        run.conversation_id,
        &mut queue,
        provider,
        account,
        window,
        resets_at,
        pending,
        false,
        unmetered,
        Some(run.execution_id),
        config,
        now,
        correlation_id,
    )
    .await?;
    limits::limit_reached_event(conn, run, provider, window, resets_at, None, correlation_id)
        .await?;
    Ok(effect)
}

/// Подписка, которую тратит разговор и которую предлагает его машина под учётной записью
/// `account`. `None` — пары «харнесс + модель» нет в реестре или машина её не предлагает.
async fn conversation_subscription_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    account: &str,
) -> Result<Option<&'static subscription_registry::Subscription>, sqlx::Error> {
    let conversation: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
        "select c.machine_id,c.harness,coalesce(nullif(d.effective_model,''),nullif(c.model,''))
           from conversations c left join conversation_derived d on d.conversation_id=c.id
          where c.id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((machine_id, harness, Some(model))) = conversation else {
        return Ok(None);
    };
    let Some(subscription) = subscription_registry::subscription_of(&harness, &model) else {
        return Ok(None);
    };
    // Показания чужой учётной записи не относятся к этой сессии.
    let offered = limits::offerings(conn, None, Some(machine_id)).await?;
    let offered = offered
        .iter()
        .any(|o| o.provider == subscription.id && o.account == account);
    Ok(offered.then_some(subscription))
}

/// Провайдер, по чьим показаниям проверять сброс удержания: у Pi своей подписки нет, а
/// сессия тратит Kimi. `None` — показания берутся у провайдера самого удержания.
pub(crate) async fn readings_provider_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<Option<&'static str>, sqlx::Error> {
    if subscription_registry::by_id(provider).is_some() {
        return Ok(None);
    }
    let Some(subscription) =
        conversation_subscription_in_tx(conn, conversation_id, account).await?
    else {
        return Ok(None);
    };
    Ok((subscription.id != provider).then_some(subscription.id))
}

/// Пара для опроса лимитов после повтора пробуждения: опрашивается подписка, по чьим
/// показаниям проверяется сброс, иначе сам провайдер удержания.
pub(crate) async fn poll_target(
    pool: &PgPool,
    conversation_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<(String, String), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    Ok(
        match readings_provider_in_tx(&mut conn, conversation_id, provider, account).await? {
            Some(readings) => (readings.to_owned(), account.to_owned()),
            None => (provider.to_owned(), account.to_owned()),
        },
    )
}

/// Конец паузы по сохранённым показаниям подписки, когда факт лимита не назвал время сброса.
/// Харнесс и модель разговора называют подписку реестра, машина — её учётную запись, а
/// `provider_limits` хранит окна. Блокировок не берёт: показания только читаются, порядок
/// блокировок хаба не меняется.
pub(crate) async fn subscription_reset_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    account: &str,
    window: Window,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    type StoredWindows = (
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<i32>,
        Option<DateTime<Utc>>,
    );
    let Some(subscription) =
        conversation_subscription_in_tx(conn, conversation_id, account).await?
    else {
        return Ok(None);
    };
    let stored: Option<StoredWindows> = sqlx::query_as(
        "select five_hour_used_permille,five_hour_resets_at,
                weekly_used_permille,weekly_resets_at,
                monthly_used_permille,monthly_resets_at,
                weekly_fable_used_permille,weekly_fable_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(subscription.id)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    // Исчерпанное окно называет сброс точнее факта без времени; из нескольких берём самый
    // поздний — до него квота подписки не вернётся. Если исчерпанных нет, годится сброс
    // окна, о котором говорит сам факт.
    let mut exhausted: Option<DateTime<Utc>> = None;
    let mut fact_window: Option<DateTime<Utc>> = None;
    for (kind, used, reset) in [
        (Window::FiveHour, stored.0, stored.1),
        (Window::Weekly, stored.2, stored.3),
        (Window::Monthly, stored.4, stored.5),
        (Window::WeeklyFable, stored.6, stored.7),
    ] {
        if !subscription.windows.contains(&kind) {
            continue;
        }
        let Some(reset) = reset.filter(|at| *at > now) else {
            continue;
        };
        if used.unwrap_or(0) >= 1000 {
            exhausted = Some(exhausted.map_or(reset, |latest| latest.max(reset)));
        }
        if kind == window {
            fact_window = Some(reset);
        }
    }
    Ok(exhausted.or(fact_window))
}

/// Общее с «кранчем» удержание: очередь уже заблокирована вызывающим, строка провайдера — тоже.
/// `one_shot` помечает одноразовое продолжение: пробуждение не откажется продолжить сессию
/// с выключенным «кранчем», но следующая остановка лимитом снова будет обычной паузой.
/// `unmetered` — своя короткая пауза разговора на модели вне подписки харнесса: сброс
/// подписки её не продлевает, а пробуждение снимает удержание по часам.
#[allow(clippy::too_many_arguments)]
async fn hold_quota_core_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    queue: &mut LockedQueue,
    provider: &str,
    account: &str,
    window: Window,
    resets_at: Option<DateTime<Utc>>,
    pending: bool,
    one_shot: bool,
    unmetered: bool,
    execution_id: Option<Uuid>,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<LimitReachedEffect, sqlx::Error> {
    // Модель без подписки не ждёт сброса подписки харнесса: без названного срока
    // повторяется через обычную короткую паузу.
    let resolved = match resets_at {
        Some(at) => Some(at),
        None if unmetered => None,
        None => subscription_reset_in_tx(conn, conversation_id, account, window, now).await?,
    };
    let candidate = millis(resolved.unwrap_or(now + delta(config.unknown_reset_retry)?));
    let holds = &mut queue.hold_reasons.0;
    let (wake_at, moved) = match holds
        .iter()
        .position(|h| is_quota(h, provider, account, window.as_str()))
    {
        Some(i) => match &holds[i] {
            HoldReason::QuotaExhausted { wake_at, .. } if *wake_at >= candidate => {
                (*wake_at, false)
            }
            _ => {
                holds[i] = HoldReason::QuotaExhausted {
                    provider: provider.into(),
                    account: account.into(),
                    window: window.as_str().into(),
                    wake_at: candidate,
                    unmetered,
                };
                (candidate, true)
            }
        },
        None => {
            holds.push(HoldReason::QuotaExhausted {
                provider: provider.into(),
                account: account.into(),
                window: window.as_str().into(),
                wake_at: candidate,
                unmetered,
            });
            (candidate, true)
        }
    };
    let weekly_reset: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select weekly_resets_at from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    let expires = weekly_reset
        .filter(|at| *at > now)
        .unwrap_or(now + TimeDelta::days(7))
        + TimeDelta::days(7);
    let resume_pending: bool = if pending {
        sqlx::query_scalar("update conversations set resume_pending=true,resume_pending_until=case when $3 or not resume_pending then $2 else coalesce(resume_pending_until,$2) end where id=$1 returning resume_pending")
            .bind(conversation_id).bind(expires).bind(moved).fetch_one(&mut *conn).await?
    } else {
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?
    };
    let hold_key = quota_key(provider, account, window.as_str());
    let mut payload = json!({"provider":provider,"window":window,"hold_key":hold_key,"resets_at":resolved.map(wire)});
    // Нагрузка `owner` прежняя, без ключа `account`.
    if account != canterlot_proto::limits::OWNER_ACCOUNT {
        payload["account"] = json!(account);
    }
    if one_shot {
        payload["one_shot"] = json!(true);
    }
    if unmetered {
        payload["unmetered"] = json!(true);
    }
    let wake_job = schedule_wake(
        conn,
        owner_id,
        conversation_id,
        &hold_key,
        wake_at + delta(config.reset_grace)?,
        &payload,
        moved,
    )
    .await?;
    let slot = queue.slot()?;
    queue
        .save(conn, &slot, execution_id, correlation_id)
        .await?;
    append(
        conn,
        conversation_id,
        "crunch_held",
        execution_id,
        json!({"provider":provider,"window":window,"reason":"quota_exhausted","wake_at":wire(wake_at),"resume_pending":resume_pending}),
        correlation_id,
    )
    .await?;
    Ok(LimitReachedEffect::Held { wake_job, wake_at })
}

/// Удержания для нового или возобновлённого разговора; вызывающий держит строку провайдера `for share`.
pub async fn initial_holds_in_tx(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
) -> Result<Vec<HoldReason>, sqlx::Error> {
    let row: Option<(bool, Time, Time)> = sqlx::query_as("select weekly_reserve_active,weekly_reserve_resets_at,weekly_resets_at from provider_limits where provider=$1 and account=$2")
        .bind(provider).bind(account).fetch_optional(conn).await?;
    Ok(match row {
        Some((true, reserve, weekly)) => vec![HoldReason::WeeklyReserve {
            provider: provider.into(),
            account: account.into(),
            resets_at: reserve.or(weekly),
        }],
        _ => Vec::new(),
    })
}

/// Смена метки харнесса в отчёте машины: удержания и обычные паузы лимита её разговоров по
/// прежней учётной записи снимаются в той же транзакции, ожидающие пробуждения отменяются, а резерв новой записи
/// выводится заново из её состояния. Квоту новой записи ставит только свежий факт лимита.
/// Возвращает разговоры, чью очередь стоит разбудить.
#[allow(clippy::too_many_arguments)]
pub async fn release_relabelled_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    provider: &str,
    old_account: &str,
    new_account: &str,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    if !limits::known_provider(provider) {
        return Ok(Vec::new());
    }
    // Порядок блокировок как везде: строки пар по порядку, потом очереди.
    let mut pairs = [old_account, new_account];
    pairs.sort_unstable();
    for account in pairs {
        limits::lock_provider(conn, provider, account).await?;
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select c.id from conversations c join queue_state q on q.conversation_id=c.id
          where c.owner_id=$1 and c.machine_id=$2 and c.harness=$3 order by c.id",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(harness)
    .fetch_all(&mut *conn)
    .await?;
    let queues = lock_queues(conn, &ids).await?;
    let mut released = Vec::new();
    for mut queue in queues {
        let id = queue.conversation_id;
        let before = queue.hold_reasons.0.len();
        queue.hold_reasons.0.retain(|hold| match hold {
            HoldReason::QuotaExhausted {
                provider: p,
                account: a,
                ..
            }
            | HoldReason::WeeklyReserve {
                provider: p,
                account: a,
                ..
            } => !(p == provider && a == old_account),
            _ => true,
        });
        let had_hold = queue.hold_reasons.0.len() != before;
        // Обычная пауза лимита без «кранча» тоже принадлежит прежней записи.
        let pauses_before = queue.pause_reasons.0.len();
        queue.pause_reasons.0.retain(|pause| {
            !matches!(pause, PauseReason::LimitReached { provider: p, account: a, .. }
                if a == old_account && p.as_deref().is_none_or(|p| p == provider))
        });
        let had_pause = queue.pause_reasons.0.len() != pauses_before;
        // Ожидающие пробуждения прежней записи больше ничего не сторожат. Строки задания
        // берутся без ожидания: под очередью ждать `scheduled_jobs` нельзя.
        let jobs: Vec<Uuid> = sqlx::query_scalar(
            "select id from scheduled_jobs
              where conversation_id=$1 and kind='wake' and state='pending'
                and payload->>'provider'=$2 and coalesce(payload->>'account','owner')=$3
              order by id for update skip locked",
        )
        .bind(id)
        .bind(provider)
        .bind(old_account)
        .fetch_all(&mut *conn)
        .await?;
        let cancelled = if jobs.is_empty() {
            0
        } else {
            sqlx::query(
                "update scheduled_jobs set state='cancelled',result='{\"reason\":\"account_changed\"}',updated_at=clock_timestamp() where id=any($1)",
            )
            .bind(&jobs)
            .execute(&mut *conn)
            .await?
            .rows_affected()
        };
        if !(had_hold || had_pause || cancelled > 0) {
            continue;
        }
        clear_resume_in_tx(conn, id, None, correlation_id).await?;
        // Модель без подписки новой записи тоже не держится: резерв не возвращается.
        if !crate::limits_exemption::next_delivery_in_tx(conn, id)
            .await?
            .is_some_and(|delivery| delivery.exempt)
        {
            for hold in initial_holds_in_tx(conn, provider, new_account).await? {
                if !queue.hold_reasons.0.iter().any(|h| h.same_reserve(&hold)) {
                    queue.hold_reasons.0.push(hold);
                }
            }
        }
        let slot = queue.slot()?;
        queue.save(conn, &slot, None, correlation_id).await?;
        release_held_notifications_in_tx(conn, id, now).await?;
        released.push(id);
    }
    Ok(released)
}

/// Сверка лимитных удержаний с моделью следующей доставки под уже взятой очередью.
/// Переход на модель без подписки снимает удержание, паузу и ожидание сброса пары
/// харнесса. Удержание помнит свой провайдер, поэтому снимаются только его строки, у
/// любой учётной записи: прежняя метка машины тоже. Остановка владельцем и прочие причины
/// остаются. Своя короткая пауза модели вне подписки (`unmetered`) при этом остаётся, а
/// уход с такой модели снимает её: модель снова тратит подписку харнесса. Обратный
/// переход ничего не ставит: это делает обычный допуск.
/// `true` — очередь изменилась и выдаче нужен толчок.
pub(crate) async fn reconcile_exemption_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    queue: &mut LockedQueue,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let Some(delivery) =
        crate::limits_exemption::next_delivery_in_tx(conn, conversation_id).await?
    else {
        return Ok(false);
    };
    let provider = canterlot_proto::harness::provider_of(&delivery.harness);
    let holds = queue.hold_reasons.0.len();
    let pauses = queue.pause_reasons.0.len();
    if delivery.exempt {
        queue.hold_reasons.0.retain(|hold| {
            !matches!(
                hold,
                HoldReason::QuotaExhausted { provider: p, unmetered: false, .. }
                    | HoldReason::WeeklyReserve { provider: p, .. }
                    if Some(p.as_str()) == provider
            )
        });
        // Обычная пауза лимита поставлена правилом подписки харнесса; своя пауза модели
        // без подписки остаётся.
        queue.pause_reasons.0.retain(|pause| {
            !matches!(pause, PauseReason::LimitReached { provider: p, unmetered: false, .. }
                if p.as_deref().is_none_or(|p| Some(p) == provider))
        });
    } else {
        // Модель снова тратит подписку: свои паузы снятой модели больше не нужны.
        queue.hold_reasons.0.retain(|hold| {
            !matches!(
                hold,
                HoldReason::QuotaExhausted {
                    unmetered: true,
                    ..
                }
            )
        });
        queue.pause_reasons.0.retain(|pause| {
            !matches!(
                pause,
                PauseReason::LimitReached {
                    unmetered: true,
                    ..
                }
            )
        });
    }
    // Ожидающие пробуждения снятой стороны больше ничего не сторожат. Строки задания
    // берутся без ожидания: под очередью ждать `scheduled_jobs` нельзя, а занятое
    // задание уже обрабатывается и само увидит, что удержания нет (`hold_gone`).
    let cancelled = sqlx::query_scalar::<_, Uuid>(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and (case when $2 then payload->>'provider'=$3 and coalesce(payload->>'unmetered','')<>'true'
                      else payload->>'unmetered'='true' end)
          order by id for update skip locked",
    )
    .bind(conversation_id)
    .bind(delivery.exempt)
    .bind(provider)
    .fetch_all(&mut *conn)
    .await?;
    if !cancelled.is_empty() {
        sqlx::query(
            "update scheduled_jobs set state='cancelled',
                    result=case when $2 then '{\"reason\":\"model_unmetered\"}'::jsonb
                                else '{\"reason\":\"model_metered\"}'::jsonb end,
                    updated_at=clock_timestamp()
              where id=any($1)",
        )
        .bind(&cancelled)
        .bind(delivery.exempt)
        .execute(&mut *conn)
        .await?;
    }
    if queue.hold_reasons.0.len() == holds
        && queue.pause_reasons.0.len() == pauses
        && cancelled.is_empty()
    {
        return Ok(false);
    }
    clear_resume_in_tx(conn, conversation_id, None, correlation_id).await?;
    let slot = queue.slot()?;
    queue.save(conn, &slot, None, correlation_id).await?;
    release_held_notifications_in_tx(conn, conversation_id, Utc::now()).await?;
    Ok(true)
}

async fn schedule_limit_check(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
    run_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let pending: Option<(Uuid, DateTime<Utc>)> = sqlx::query_as("select id,run_at from scheduled_jobs where kind='limit_check' and state='pending' and payload->>'provider'=$1 and coalesce(payload->>'account','owner')=$2 for update skip locked")
        .bind(provider).bind(account).fetch_optional(&mut *conn).await?;
    match pending {
        // Окно резерва сдвинулось: проверка раньше нового сброса бессмысленна.
        Some((id, at)) if at < run_at => {
            sqlx::query("update scheduled_jobs set run_at=$2,attempts=0,failures=0,updated_at=clock_timestamp() where id=$1")
                .bind(id).bind(run_at).execute(&mut *conn).await?;
        }
        Some(_) => {}
        None => {
            sqlx::query("insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload) select $1,'limit_check',$2,null,$3,$5::jsonb where not exists(select 1 from scheduled_jobs where kind='limit_check' and state='pending' and payload->>'provider'=$4 and coalesce(payload->>'account','owner')=$6) on conflict do nothing")
                .bind(Uuid::now_v7()).bind(owner_id).bind(run_at).bind(provider).bind(provider_payload(provider, account)).bind(account).execute(&mut *conn).await?;
        }
    }
    Ok(())
}

async fn lock_queues(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<LockedQueue>, sqlx::Error> {
    sqlx::query_as("select * from queue_state where conversation_id=any($1) order by conversation_id for update")
        .bind(ids).fetch_all(conn).await
}

/// Обработчик задания `limit_rule`; вызывается только планировщиком, никогда из пакета SJ или CJ.
pub async fn apply_weekly_rule_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<WeeklyEffect, sqlx::Error> {
    let mut effect = WeeklyEffect::default();
    if !limits::known_provider(provider) {
        return Ok(effect);
    }
    limits::lock_provider(conn, provider, account).await?;
    let (active, used, current_resets, reserve_resets, low_count): (bool, Option<i32>, Time, Time, i16) = sqlx::query_as("select weekly_reserve_active,weekly_used_permille,weekly_resets_at,weekly_reserve_resets_at,weekly_low_count from provider_limits where provider=$1 and account=$2")
        .bind(provider).bind(account).fetch_one(&mut *conn).await?;
    if !active {
        return Ok(effect);
    }
    let settings = crate::limit_settings::effective(conn, owner_id, config).await?;
    let harnesses = harness::harnesses_of(provider);
    let Some(threshold) = settings.reserve_threshold_permille() else {
        // Владелец выключил резерв: снимаем удержания тем же путём, что и обычный выход.
        leave(
            conn,
            owner_id,
            provider,
            account,
            &harnesses,
            now,
            correlation_id,
            &mut effect,
        )
        .await?;
        return Ok(effect);
    };
    let new_window = matches!((current_resets, reserve_resets), (Some(current), Some(entered)) if current > entered + TimeDelta::hours(1));
    if (new_window && used.is_some_and(|u| u < threshold)) || low_count >= 2 {
        leave(
            conn,
            owner_id,
            provider,
            account,
            &harnesses,
            now,
            correlation_id,
            &mut effect,
        )
        .await?;
        return Ok(effect);
    }
    let mut resets_at = reserve_resets.or(current_resets);
    if new_window {
        // Новое окно всё ещё выше порога: резерв продолжается до его сброса.
        sqlx::query("update provider_limits set weekly_reserve_resets_at=$2,weekly_low_count=0,weekly_low_at=null where provider=$1 and account=$3")
            .bind(provider).bind(current_resets).bind(account).execute(&mut *conn).await?;
        resets_at = current_resets;
    }
    let ids: Vec<Uuid> =
        sqlx::query_scalar(conversations_of_account!("and not q.closed order by c.id"))
            .bind(owner_id)
            .bind(&harnesses)
            .bind(account)
            .fetch_all(&mut *conn)
            .await?;
    let queues = lock_queues(conn, &ids).await?;
    let deliveries = crate::limits_exemption::next_deliveries_in_tx(conn, &ids).await?;
    let overridden: Vec<Uuid> = sqlx::query_scalar(
        "select id from conversations where id=any($1) and reserve_override_until > $2 order by id",
    )
    .bind(&ids)
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    let hold = HoldReason::WeeklyReserve {
        provider: provider.into(),
        account: account.into(),
        resets_at,
    };
    for mut queue in queues {
        let id = queue.conversation_id;
        if deliveries.get(&id).is_some_and(|delivery| delivery.exempt) {
            // Модель без подписки резерв этого провайдера не тратит: удержание пары,
            // оставшееся от прежней модели, снимается тем же замком очереди.
            let before = queue.hold_reasons.0.len();
            queue
                .hold_reasons
                .0
                .retain(|h| !is_weekly(h, provider, account));
            if queue.hold_reasons.0.len() != before {
                let slot = queue.slot()?;
                queue.save(conn, &slot, None, correlation_id).await?;
                release_held_notifications_in_tx(conn, id, now).await?;
                effect.left.push(id);
            }
            continue;
        }
        if queue.closed || overridden.contains(&id) {
            continue;
        }
        let holds = &mut queue.hold_reasons.0;
        let entered = match holds.iter().position(|h| is_weekly(h, provider, account)) {
            Some(i) if holds[i] == hold => continue,
            Some(i) => {
                holds[i] = hold.clone();
                false
            }
            None => {
                holds.push(hold.clone());
                true
            }
        };
        let slot = queue.slot()?;
        if entered {
            effect.entered.push(id);
            // Ввод, ждущий вложений, не передаётся внутри резерва.
            if crate::delivery::control::withdraw_dispatch(conn, &slot)
                .await?
                .is_some()
            {
                effect.withdrawn.push(id);
            }
        }
        queue.save(conn, &slot, None, correlation_id).await?;
        if entered {
            let pending: bool =
                sqlx::query_scalar("select resume_pending from conversations where id=$1")
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await?;
            append(
                conn,
                id,
                "crunch_held",
                None,
                json!({"provider":provider,"window":"weekly","reason":"weekly_reserve","wake_at":resets_at.map(wire),"resume_pending":pending}),
                correlation_id,
            )
            .await?;
        }
    }
    let check_at = match resets_at {
        Some(at) => at + delta(config.reset_grace)?,
        None => now + delta(verify_delay(config, 0))?,
    };
    schedule_limit_check(conn, owner_id, provider, account, check_at).await?;
    if new_window {
        limits::emit_changed(
            conn,
            owner_id,
            provider,
            account,
            Window::Weekly,
            correlation_id,
        )
        .await?;
    }
    Ok(effect)
}

/// Состояние резерва строки провайдера: флаг, недельный расход, сброс недели,
/// сброс окна входа и счётчик подтверждений выхода.
type ReserveState = (
    bool,
    Option<i32>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    i16,
);

/// Пересчёт недельного резерва после смены порогов владельцем. Действующие значения
/// читаются из БД; вход ставит флаг и удержания тем же правилом `limit_rule`, выход
/// снимает их `leave` — тем же путём, что и подтверждённый сброс окна.
pub async fn reapply_reserve_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let settings = crate::limit_settings::effective(conn, owner_id, config).await?;
    let threshold = settings.reserve_threshold_permille();
    // Порядок блокировок как у приёма отчётов лимитов: сначала все строки провайдеров
    // в отсортированном порядке, потом события и очереди. Иначе смена порогов и отчёт
    // по разным провайдерам берут строки в разном порядке и ловят взаимоблокировку.
    let advertised: Vec<(String, String)> = sqlx::query_as(
        "select mh.provider, mh.account from machine_harnesses mh
           join machines m on m.id=mh.machine_id
          where m.owner_id=$1 and mh.provider <> ''
         union
         select provider, account from provider_limits where weekly_reserve_active
         union
         select h->>'provider', coalesce(h->>'account','owner')
           from conversations c
           join queue_state q on q.conversation_id=c.id
           cross join lateral jsonb_array_elements(q.hold_reasons) h
          where c.owner_id=$1 and h->>'reason'='weekly_reserve'
            and coalesce(h->>'provider','') <> ''",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut providers: std::collections::BTreeSet<(String, String)> =
        advertised.into_iter().collect();
    // Сессия в кранче без удержания тоже помнит провайдера и учётную запись через свой харнесс.
    let waiting: Vec<(String, String)> = sqlx::query_as(
        "select distinct c.harness, coalesce(mh.account,'owner') from conversations c
           left join machine_harnesses mh on mh.machine_id=c.machine_id and mh.harness=c.harness
          where c.owner_id=$1 and (c.resume_pending or c.reserve_override_until is not null)",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    providers.extend(waiting.iter().filter_map(|(harness, account)| {
        harness::provider_of(harness).map(|provider| (provider.to_owned(), account.clone()))
    }));
    providers.retain(|(provider, _)| limits::known_provider(provider));
    for (provider, account) in &providers {
        limits::lock_provider(conn, provider, account).await?;
    }

    for (provider, account) in providers {
        let row: Option<ReserveState> = sqlx::query_as(
            "select weekly_reserve_active,weekly_used_permille,weekly_resets_at,weekly_reserve_resets_at,weekly_low_count from provider_limits where provider=$1 and account=$2",
        )
        .bind(&provider)
        .bind(&account)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((active, used, weekly_resets, _reserve_resets, _low_count)) = row else {
            continue;
        };
        let Some(threshold) = threshold else {
            // Резерв выключен: снимаем удержания тем же путём, что и обычный выход.
            if active {
                let harnesses = harness::harnesses_of(&provider);
                let mut effect = WeeklyEffect::default();
                leave(
                    conn,
                    owner_id,
                    &provider,
                    &account,
                    &harnesses,
                    now,
                    correlation_id,
                    &mut effect,
                )
                .await?;
            }
            continue;
        };
        let exit = threshold - i32::from(config.reserve_exit_hysteresis_permille);
        let used = used.unwrap_or(0);
        if active {
            if used < exit {
                let harnesses = harness::harnesses_of(&provider);
                let mut effect = WeeklyEffect::default();
                leave(
                    conn,
                    owner_id,
                    &provider,
                    &account,
                    &harnesses,
                    now,
                    correlation_id,
                    &mut effect,
                )
                .await?;
                continue;
            }
            // Порог сменился: старые подтверждения выхода относятся к прежнему порогу.
            sqlx::query("update provider_limits set weekly_low_count=0,weekly_low_at=null where provider=$1 and account=$2")
                .bind(&provider)
                .bind(&account)
                .execute(&mut *conn)
                .await?;
            if used >= threshold {
                apply_weekly_rule_in_tx(
                    conn,
                    owner_id,
                    &provider,
                    &account,
                    config,
                    now,
                    correlation_id,
                )
                .await?;
            }
            continue;
        }
        if used >= threshold {
            sqlx::query("update provider_limits set weekly_reserve_active=true,weekly_reserve_resets_at=$2,weekly_low_count=0,weekly_low_at=null,updated_at=$3 where provider=$1 and account=$4")
                .bind(&provider)
                .bind(weekly_resets)
                .bind(now)
                .bind(&account)
                .execute(&mut *conn)
                .await?;
            apply_weekly_rule_in_tx(
                conn,
                owner_id,
                &provider,
                &account,
                config,
                now,
                correlation_id,
            )
            .await?;
            limits::emit_changed(
                conn,
                owner_id,
                &provider,
                &account,
                Window::Weekly,
                correlation_id,
            )
            .await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn leave(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
    harnesses: &[&str],
    now: DateTime<Utc>,
    correlation_id: Uuid,
    effect: &mut WeeklyEffect,
) -> Result<(), sqlx::Error> {
    sqlx::query("update provider_limits set weekly_reserve_active=false,weekly_reserve_resets_at=null,weekly_low_count=0,weekly_low_at=null,updated_at=$2 where provider=$1 and account=$3")
        .bind(provider).bind(now).bind(account).execute(&mut *conn).await?;
    // Разговоры берутся по самому удержанию, а не только по нынешней записи: разговор мог уйти
    // из неё без смены метки (харнесса не было в отчётах), и тогда его не снял бы никто.
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select c.id from conversations c join queue_state q on q.conversation_id=c.id
           left join machine_harnesses mh on mh.machine_id=c.machine_id and mh.harness=c.harness
          where c.owner_id=$1 and c.harness=any($2)
            and (exists(select 1 from jsonb_array_elements(q.hold_reasons) h
                         where h->>'reason'='weekly_reserve' and h->>'provider'=$4
                           and coalesce(h->>'account','owner')=$3)
                 or (coalesce(mh.account,'owner')=$3 and c.reserve_override_until is not null))
          order by c.id",
    )
    .bind(owner_id)
    .bind(harnesses)
    .bind(account)
    .bind(provider)
    .fetch_all(&mut *conn)
    .await?;
    let queues = lock_queues(conn, &ids).await?;
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        owner_id: Uuid,
        crunch_enabled: bool,
        resume_pending: bool,
        reserve_override_until: Option<DateTime<Utc>>,
        /// Разговор всё ещё на этой учётной записи: разрешение обойти резерв — её.
        on_account: bool,
    }
    let rows: Vec<Row> = sqlx::query_as("select id,owner_id,crunch_enabled,resume_pending,reserve_override_until,coalesce((select h.account from machine_harnesses h where h.machine_id=c.machine_id and h.harness=c.harness),'owner')=$2 as on_account from conversations c where id=any($1) order by id for no key update")
        .bind(&ids).bind(account).fetch_all(&mut *conn).await?;
    let hold_key = weekly_key(provider, account);
    let mut payload =
        json!({"provider":provider,"window":"weekly","hold_key":hold_key,"verified":true});
    if account != canterlot_proto::limits::OWNER_ACCOUNT {
        payload["account"] = json!(account);
    }
    for (mut queue, row) in queues.into_iter().zip(rows) {
        let id = queue.conversation_id;
        debug_assert_eq!(id, row.id);
        let before = queue.hold_reasons.0.len();
        queue
            .hold_reasons
            .0
            .retain(|h| !is_weekly(h, provider, account));
        let had = queue.hold_reasons.0.len() != before;
        if had {
            effect.left.push(id);
        }
        let slot = queue.slot()?;
        queue.save(conn, &slot, None, correlation_id).await?;
        if had {
            release_held_notifications_in_tx(conn, id, now).await?;
        }
        if row.on_account && row.reserve_override_until.is_some() {
            sqlx::query("update conversations set reserve_override_until=null where id=$1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            append(
                conn,
                id,
                "crunch_changed",
                None,
                json!({"enabled":row.crunch_enabled,"resume_pending":row.resume_pending,"reserve_override_until":null}),
                correlation_id,
            )
            .await?;
        }
        // Будятся только сессии в «кранче», которые остановил лимит.
        if row.crunch_enabled && row.resume_pending && !queue.closed {
            schedule_wake(conn, row.owner_id, id, &hold_key, now, &payload, false).await?;
            effect.woken.push(id);
        }
    }
    limits::emit_changed(
        conn,
        owner_id,
        provider,
        account,
        Window::Weekly,
        correlation_id,
    )
    .await
}

#[derive(Deserialize)]
struct WakePayload {
    provider: String,
    /// Нет в нагрузке `owner` и в заданиях, поставленных до учётных записей.
    #[serde(default = "crate::model::owner_account")]
    account: String,
    window: String,
    #[serde(default)]
    verified: bool,
    #[serde(default)]
    resets_at: Option<DateTime<Utc>>,
    /// Одноразовое продолжение по паузе лимита: «кранч» выключен, но это пробуждение продолжает.
    #[serde(default)]
    one_shot: bool,
}

/// Что говорят показания о сбросе окна после срока `wake_at`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResetCheck {
    Verified,
    /// Показание снято после срока, но сброса не показывает: опрос работает, окно не сбросилось.
    NotReset,
    /// После срока показаний нет: сбой опроса не должен держать сессию вечно.
    NoReading,
}

pub(crate) async fn check_reset(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    window: Window,
    wake_at: DateTime<Utc>,
) -> Result<ResetCheck, sqlx::Error> {
    // Окна больше нет у провайдера: ограничивать им нечему, сброс подтверждён отчётом после срока.
    if window == Window::FiveHour {
        let absent: Option<DateTime<Utc>> = sqlx::query_scalar(
            "select five_hour_absent_at from provider_limits where provider=$1 and account=$2",
        )
        .bind(provider)
        .bind(account)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
        if absent.is_some_and(|at| at >= wake_at) {
            return Ok(ResetCheck::Verified);
        }
    }
    let row: Option<Reading> = sqlx::query_as(match window {
        Window::Weekly => "select weekly_used_permille,weekly_resets_at,weekly_observed_at from provider_limits where provider=$1 and account=$2",
        Window::FiveHour => "select five_hour_used_permille,five_hour_resets_at,five_hour_observed_at from provider_limits where provider=$1 and account=$2",
        Window::Monthly => "select monthly_used_permille,monthly_resets_at,monthly_observed_at from provider_limits where provider=$1 and account=$2",
        Window::WeeklyFable => "select weekly_fable_used_permille,weekly_fable_resets_at,weekly_fable_observed_at from provider_limits where provider=$1 and account=$2",
    }).bind(provider).bind(account).fetch_optional(conn).await?;
    // Повтор доналимитного наблюдения не может подтвердить сброс: нужен более поздний сброс,
    // а без времени сброса - наблюдение не раньше ожидаемого.
    Ok(match row {
        Some((Some(used), resets, Some(observed))) if used < 1000 => match resets {
            Some(resets) if resets > wake_at => ResetCheck::Verified,
            None if observed >= wake_at => ResetCheck::Verified,
            _ if observed >= wake_at => ResetCheck::NotReset,
            _ => ResetCheck::NoReading,
        },
        Some((_, _, Some(observed))) if observed >= wake_at => ResetCheck::NotReset,
        _ => ResetCheck::NoReading,
    })
}

/// Подтверждение сброса с оглядкой на точность показаний: оценочный отсчёт сам сброс не
/// доказывает, даже если его `resets_at` уже сдвинут. Нужны два отдельных отсчёта после
/// `wake_at`, каждый из которых показывает сброс; точное показание доказывает сброс одно.
async fn check_reset_confirmed(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    window: Window,
    wake_at: DateTime<Utc>,
) -> Result<ResetCheck, sqlx::Error> {
    let check = check_reset(conn, provider, account, window, wake_at).await?;
    if check != ResetCheck::Verified {
        return Ok(check);
    }
    let confidence: Option<String> = sqlx::query_scalar(
        "select data_confidence from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let confidence = DataConfidence::from_stored(confidence.as_deref().unwrap_or("exact"));
    if confidence == DataConfidence::Exact {
        return Ok(ResetCheck::Verified);
    }
    // Исчезнувшее пятичасовое окно подтверждает отчёт об отсутствии, а не показание.
    if window == Window::FiveHour {
        let absent: Option<DateTime<Utc>> = sqlx::query_scalar(
            "select five_hour_absent_at from provider_limits where provider=$1 and account=$2",
        )
        .bind(provider)
        .bind(account)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
        if absent.is_some_and(|at| at >= wake_at) {
            return Ok(ResetCheck::Verified);
        }
    }
    // Считаются только отсчёты, которые сами показывают сброс: предшествующий `NotReset`
    // подтверждением не является, а ранний сдвиг `resets_at` стоит до срока.
    let readings: i64 = sqlx::query_scalar(
        "select count(distinct observed_at) from limit_snapshots
         where provider=$1 and account=$4 and window_kind=$2 and observed_at >= $3
           and used_permille < 1000
           and (resets_at > $3 or resets_at is null)",
    )
    .bind(provider)
    .bind(window.as_str())
    .bind(wake_at)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    if readings < 2 {
        // Один оценочный отсчёт сброс не доказывает: его подтвердит второй отсчёт или
        // точное показание, иначе сработает запасной путь по часам.
        return Ok(ResetCheck::NoReading);
    }
    Ok(ResetCheck::Verified)
}

/// Пробуждение «кранча»: подтверждение по лимитам, снятие удержания и, если можно, текст продолжения.
pub async fn handle_wake_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<JobOutcome, sqlx::Error> {
    let (Ok(payload), Some(id)) = (
        serde_json::from_value::<WakePayload>(job.payload.clone()),
        job.conversation_id,
    ) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let window = match window_from_wire(&payload.window) {
        Some(window) => window,
        None => return Ok(JobOutcome::Cancelled("invalid_payload")),
    };
    let provider = payload.provider.as_str();
    let account = payload.account.as_str();
    if !limits::known_provider(provider) || !canterlot_proto::limits::valid_account(account) {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    }
    // Порядок блокировок: задание, строка пары, очередь, разговор.
    limits::share_provider(conn, provider, account).await?;
    let mut by_clock = false;
    let mut episode_wake_at = None;
    if !payload.verified {
        let holds: Option<Json<Vec<HoldReason>>> =
            sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        let hold = holds.and_then(|h| {
            h.0.into_iter().find_map(|h| match h {
                HoldReason::QuotaExhausted {
                    provider: p,
                    account: a,
                    window: w,
                    wake_at,
                    unmetered,
                } if p == provider && a == account && w == window.as_str() => {
                    Some((wake_at, unmetered))
                }
                _ => None,
            })
        });
        let Some((wake_at, unmetered)) = hold else {
            return Ok(JobOutcome::Cancelled("hold_gone"));
        };
        episode_wake_at = Some(wake_at);
        let due = wake_at + delta(config.reset_grace)?;
        if now < due {
            return Ok(JobOutcome::Retry {
                at: due,
                poll: false,
            });
        }
        // Своя пауза модели вне подписки снимается по часам, пока следующая доставка
        // остаётся на такой модели: подписка харнесса к ней не относится, и её
        // показания не нужны.
        let still_exempt = crate::limits_exemption::next_delivery_in_tx(conn, id)
            .await?
            .is_some_and(|delivery| delivery.exempt);
        if unmetered && still_exempt {
            by_clock = true;
        } else {
            let readings_provider = readings_provider_in_tx(conn, id, provider, account).await?;
            match check_reset_confirmed(
                conn,
                readings_provider.unwrap_or(provider),
                account,
                window,
                wake_at,
            )
            .await?
            {
                ResetCheck::Verified => {}
                ResetCheck::NoReading if now >= wake_at + delta(config.unverified_wake_after)? => {
                    by_clock = true;
                    tracing::warn!(
                        kind = "crunch_wake_unverified",
                        provider,
                        window = window.as_str(),
                        "crunch hold released by the clock without a fresh reading"
                    );
                }
                ResetCheck::NotReset | ResetCheck::NoReading => {
                    return Ok(JobOutcome::Retry {
                        at: now + delta(verify_delay(config, job.attempts))?,
                        poll: true,
                    });
                }
            }
        }
    }
    let mut queue: LockedQueue =
        match sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
        {
            Some(queue) => queue,
            None => return Ok(JobOutcome::Cancelled("conversation_not_found")),
        };
    clear_resume_in_tx(conn, id, Some(now), correlation_id).await?;
    let (crunch, mut resume_pending, resume_text, pending_until): (
        bool,
        bool,
        Option<String>,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "select crunch_enabled,resume_pending,crunch_resume_text,resume_pending_until
         from conversations where id=$1 for no key update",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    // Одноразовое продолжение по паузе лимита идёт тем же путём, что и «кранч».
    let resume_allowed = crunch || payload.one_shot;
    if payload.verified {
        // Пробуждение после сброса недели создано правилом, уже снявшим удержание `weekly_reserve`.
        if !resume_allowed || !resume_pending {
            return Ok(JobOutcome::Cancelled("not_resumable"));
        }
    } else {
        let Some(i) = queue
            .hold_reasons
            .0
            .iter()
            .position(|h| is_quota(h, provider, account, window.as_str()))
        else {
            return Ok(JobOutcome::Cancelled("hold_gone"));
        };
        queue.hold_reasons.0.remove(i);
    }
    let live = matches!(
        executions::live(conn, id).await?,
        Some((
            _,
            _,
            ExecutionState::Created | ExecutionState::Starting | ExecutionState::Running
        ))
    );
    let (resume_queued, owner_queued): (bool, bool) = sqlx::query_as("select exists(select 1 from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine') and idempotency_key like 'wake:%'), exists(select 1 from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine') and idempotency_key not like 'wake:%')")
        .bind(id).fetch_one(&mut *conn).await?;
    let reserve: bool = sqlx::query_scalar(
        "select coalesce((select weekly_reserve_active from provider_limits where provider=$1 and account=$2),false)",
    )
    .bind(provider)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    let skipped = if queue.closed {
        Some("closed")
    } else if !resume_allowed {
        Some("crunch_disabled")
    } else if !live {
        // Мёртвому процессу текст не ставится: исполнения автоматика не запускает (E-7).
        Some("no_live_execution")
    } else if resume_queued {
        resume_pending = false;
        Some("resume_already_queued")
    } else if owner_queued {
        // Продолжением становится уже стоящий ввод владельца.
        resume_pending = false;
        Some("queue_not_empty")
    } else if !queue.pause_reasons.0.is_empty() {
        Some("paused")
    } else if !resume_pending {
        Some("not_pending")
    } else if reserve {
        // Автоматика в резерв не заходит, даже для переопределённой сессии.
        Some("weekly_reserve")
    } else {
        None
    };
    if matches!(skipped, Some("closed" | "crunch_disabled" | "paused")) {
        resume_pending = false;
    }
    let slot = queue.slot()?;
    queue.save(conn, &slot, None, correlation_id).await?;
    // Удержание снято здесь; доставка сама перепроверит оставшиеся удержания.
    release_held_notifications_in_tx(conn, id, now).await?;
    let mut input_id = None;
    if skipped.is_none() {
        resume_pending = false;
        sqlx::query("update conversations set resume_pending=false where id=$1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
        let text = resume_text
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| config.default_resume_text.clone());
        let resets_at = payload.resets_at.or(episode_wake_at);
        let request = SubmitInput {
            owner_id: job.owner_id,
            conversation_id: id,
            idempotency_key: format!("wake:{}", job.id),
            content: vec![ContentBlock::Text { text }],
            received_at: now,
            correlation_id,
            origin: Some(json!({
                "kind": "event",
                "chain_depth": 0,
                "event": crate::session_tools::origin::HubEvent {
                    kind: "limit_resumed".into(),
                    provider: Some(provider.into()),
                    window: Some(window.as_str().into()),
                    resets_at,
                    ..Default::default()
                },
            })),
        };
        match submit_input_in_tx(conn, &request).await {
            Ok(submitted) => input_id = Some(submitted.input_id),
            Err(SubmitError::Db(e)) => return Err(e),
            Err(_) => return Err(sqlx::Error::Protocol("wake submit rejected".into())),
        }
    } else {
        sqlx::query(
            "update conversations set resume_pending=$2 where id=$1 and resume_pending<>$2",
        )
        .bind(id)
        .bind(resume_pending)
        .execute(&mut *conn)
        .await?;
    }
    // Ход срезан лимитом, живого исполнения нет: сам разговор не продолжится. Родитель
    // должен узнать об этом заметкой, иначе делегат останется молча ждать сообщения.
    if skipped == Some("no_live_execution")
        && resume_pending
        && !queue.pause_reasons.0.contains(&PauseReason::UserStop)
    {
        // Ключ заметки — срок сброса этого эпизода. У двух пятичасовых пауз в одной
        // неделе `resume_pending_until` совпадает, а срок сброса разный; повтор той же
        // паузы видит тот же срок. Недельный резерв срока в задании не несёт, для него
        // остаётся `resume_pending_until`, который меняется вместе с неделей.
        let mut episode = episode_wake_at.map(wire);
        if episode.is_none()
            && let Some(hold_key) = job.payload.get("hold_key").and_then(Value::as_str)
        {
            episode = sqlx::query_scalar(
                "select payload->>'resets_at' from scheduled_jobs
                 where conversation_id=$1 and kind='wake' and payload->>'hold_key'=$2
                   and payload->>'resets_at' is not null
                 order by created_at desc,id desc limit 1",
            )
            .bind(id)
            .bind(hold_key)
            .fetch_optional(&mut *conn)
            .await?;
        }
        let dedupe = episode
            .or_else(|| pending_until.map(|at| at.timestamp_millis().to_string()))
            .map_or_else(
                || format!("crunch-reset:{}", job.id),
                |key| format!("crunch-reset:{id}:{key}"),
            );
        let resets_at = payload.resets_at.or(episode_wake_at).or(pending_until);
        queue_no_live_note_in_tx(
            conn,
            job.owner_id,
            id,
            provider,
            window,
            resets_at,
            &dedupe,
            now,
        )
        .await?;
    }
    let result = json!({"input_id":input_id,"skipped":skipped,"resume_pending":resume_pending,"by_clock":by_clock});
    append(
        conn,
        id,
        "crunch_woken",
        None,
        json!({"provider":provider,"window":window,"hold_key":job.payload["hold_key"],"input_id":input_id,"skipped":skipped,"resume_pending":resume_pending}),
        correlation_id,
    )
    .await?;
    Ok(JobOutcome::Done(result))
}

/// Заметка родителю о срезанном лимитом ходе: разговор не продолжится сам, нужен ввод.
/// Идёт обычным заданием `note`, поэтому удержание лимитом у родителя его тоже отложит.
#[allow(clippy::too_many_arguments)]
async fn queue_no_live_note_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    provider: &str,
    window: Window,
    resets_at: Option<DateTime<Utc>>,
    dedupe_key: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let child: Option<(String, Option<Uuid>)> = sqlx::query_as(
        "select title,parent_conversation_id from conversations
         where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((title, Some(parent))) = child else {
        return Ok(());
    };
    if parent == conversation_id {
        return Ok(());
    }
    let parent_alive: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations
          where id=$1 and owner_id=$2 and trashed_at is null)",
    )
    .bind(parent)
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await?;
    if !parent_alive {
        return Ok(());
    }
    let title = crate::session_tools::origin::clean_title(&title);
    let text = format!(
        "[canterlot] Session \"{title}\" (id {conversation_id}) was paused by the \
         {provider} {} limit; the limit has reset, but its turn was cut and there is \
         no live execution, so it will not continue on its own. Send it a message to \
         continue, or stop it.",
        window.as_str()
    );
    let mut note = crate::session_tools::origin::note_origin(0);
    if let Some(object) = note.as_object_mut() {
        // Заметка называет делегата и переживает его удаление: по `from` PWA даёт ссылку.
        object.insert("from".into(), json!(conversation_id));
        object.insert("title".into(), json!(title));
    }
    let origin = crate::session_tools::origin::with_event(
        note,
        crate::session_tools::origin::HubEvent {
            kind: "quota_paused".into(),
            session_id: Some(conversation_id),
            provider: Some(provider.into()),
            window: Some(window.as_str().into()),
            resets_at,
            reason: Some("no_live_execution".into()),
            ..Default::default()
        },
    );
    crate::session_tools::subs::queue_note_in_tx(
        conn,
        owner_id,
        parent,
        now,
        text,
        origin,
        dedupe_key.to_owned(),
    )
    .await?;
    Ok(())
}

/// Проверка на уровне провайдера: замечает сброс недели, когда живых сессий нет.
pub async fn handle_limit_check_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<JobOutcome, sqlx::Error> {
    let Some(provider) = job
        .payload
        .get("provider")
        .and_then(Value::as_str)
        .filter(|p| limits::known_provider(p))
    else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    // Нет ключа `account` — нагрузка `owner` или задание, поставленное до учётных записей.
    let account = job
        .payload
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or(canterlot_proto::limits::OWNER_ACCOUNT);
    if !canterlot_proto::limits::valid_account(account) {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    }
    limits::lock_provider(conn, provider, account).await?;
    let (active, entered, observed): (bool, Time, Time) = sqlx::query_as(
        "select weekly_reserve_active,weekly_reserve_resets_at,weekly_observed_at from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    if !active {
        return Ok(JobOutcome::Done(json!({"reserve_active":false})));
    }
    // Резерв дождался сброса недели, а показаний после него нет: сессии не ждут починки опроса.
    if let Some(entered) = entered
        && now >= entered + delta(config.unverified_wake_after)?
        && observed.is_none_or(|at| at < entered)
    {
        let mut effect = WeeklyEffect::default();
        let harnesses = harness::harnesses_of(provider);
        leave(
            conn,
            job.owner_id,
            provider,
            account,
            &harnesses,
            now,
            correlation_id,
            &mut effect,
        )
        .await?;
        tracing::warn!(
            kind = "crunch_reserve_left_unverified",
            provider,
            "weekly reserve left by the clock without a fresh reading"
        );
        return serde_json::to_value(&effect)
            .map(JobOutcome::Done)
            .map_err(|e| sqlx::Error::Encode(Box::new(e)));
    }
    let attempt = usize::try_from(job.attempts).unwrap_or(0);
    let wait = config
        .verify_backoff
        .get(attempt)
        .copied()
        .unwrap_or_else(|| floor(config, provider));
    Ok(JobOutcome::Retry {
        at: now + delta(wait)?,
        poll: true,
    })
}

/// Отказ от «кранча»: удержание по лимиту становится паузой `limit_reached`, пробуждения отменяются.
pub(crate) async fn disable_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let holds = std::mem::take(&mut queue.hold_reasons.0);
    for hold in holds {
        let HoldReason::QuotaExhausted {
            provider,
            account,
            window,
            wake_at,
            unmetered,
        } = hold
        else {
            queue.hold_reasons.0.push(hold);
            continue;
        };
        let known: Option<Option<String>> = sqlx::query_scalar("select payload->>'resets_at' from scheduled_jobs where conversation_id=$1 and kind='wake' and payload->>'hold_key'=$2 order by created_at desc limit 1")
            .bind(conversation_id).bind(quota_key(&provider, &account, &window)).fetch_optional(&mut *conn).await?;
        let resets_at = match known {
            Some(Some(at)) => DateTime::parse_from_rfc3339(&at)
                .ok()
                .map(|at| at.with_timezone(&Utc)),
            Some(None) => None,
            None => Some(wake_at),
        };
        let pause = PauseReason::LimitReached {
            provider: Some(provider),
            account,
            window: Some(window),
            resets_at,
            unmetered,
            model: None,
        };
        if !queue.pause_reasons.0.contains(&pause) {
            queue.pause_reasons.0.push(pause);
        }
    }
    let jobs: Vec<Uuid> = sqlx::query_scalar("select id from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending' for update skip locked")
        .bind(conversation_id).fetch_all(&mut *conn).await?;
    sqlx::query("update scheduled_jobs set state='cancelled',result='{\"reason\":\"crunch_disabled\"}',updated_at=clock_timestamp() where id=any($1)")
        .bind(&jobs).execute(&mut *conn).await?;
    sqlx::query("update conversations set resume_pending=false where id=$1")
        .bind(conversation_id)
        .execute(&mut *conn)
        .await?;
    let slot = queue.slot()?;
    queue.save(conn, &slot, None, correlation_id).await?;
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    release_held_notifications_in_tx(conn, conversation_id, now).await
}

/// Ручное продолжение одной сессии за счёт резерва; другие сессии сохраняют удержание.
pub async fn spend_reserve(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    key: &str,
    now: DateTime<Utc>,
    dispatcher: &Dispatcher,
    correlation_id: Uuid,
) -> Result<SpendOutcome, CrunchError> {
    let found: Option<(String, Uuid)> =
        sqlx::query_as("select harness, machine_id from conversations where id=$1 and owner_id=$2")
            .bind(conversation_id)
            .bind(owner_id)
            .fetch_optional(pool)
            .await?;
    let Some((harness, machine_id)) = found else {
        return Err(CrunchError::NotFound);
    };
    let provider = harness::provider_of(&harness);
    // Учётная запись берётся с машины разговора: резерв у каждой её свой.
    let account =
        limits::harness_account(&mut *pool.acquire().await?, machine_id, &harness).await?;
    let request = json!({"conversation_id": conversation_id});
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "spend_reserve",
        &request,
        Some(conversation_id),
        move |conn| {
            Box::pin(spend_in_tx(
                conn,
                owner_id,
                conversation_id,
                provider,
                account.clone(),
                now,
                correlation_id,
            ))
        },
    )
    .await?;
    if outcome.value == SpendOutcome::Continued {
        dispatcher.trigger(conversation_id);
    }
    Ok(outcome.value)
}

async fn spend_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    provider: Option<&'static str>,
    account: String,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<SpendOutcome, CrunchError> {
    if let Some(provider) = provider {
        limits::share_provider(conn, provider, &account).await?;
    }
    let mut queue: LockedQueue = sqlx::query_as("select q.* from queue_state q join conversations c on c.id=q.conversation_id where c.id=$1 and c.owner_id=$2 for update of q")
        .bind(id).bind(owner_id).fetch_optional(&mut *conn).await?.ok_or(CrunchError::NotFound)?;
    let (crunch, resume_pending, until): (bool, bool, Option<DateTime<Utc>>) = sqlx::query_as("select crunch_enabled,resume_pending,reserve_override_until from conversations where id=$1 for no key update")
        .bind(id).fetch_one(&mut *conn).await?;
    let Some(provider) = provider else {
        return Ok(SpendOutcome::NotHeld);
    };
    let (active, weekly_resets): (bool, Option<DateTime<Utc>>) = sqlx::query_as(
        "select weekly_reserve_active,weekly_resets_at from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(&account)
    .fetch_one(&mut *conn)
    .await?;
    let overridden = until.is_some_and(|until| until > now);
    let stored = queue
        .hold_reasons
        .0
        .iter()
        .position(|h| is_weekly(h, provider, &account));
    if stored.is_none() && !(active && !overridden) {
        return Ok(if overridden {
            SpendOutcome::AlreadyContinued
        } else {
            SpendOutcome::NotHeld
        });
    }
    if let Some(i) = stored {
        queue.hold_reasons.0.remove(i);
    }
    let until = weekly_resets
        .filter(|at| *at > now)
        .unwrap_or(now + TimeDelta::days(7));
    sqlx::query("update conversations set reserve_override_until=$2,updated_at=clock_timestamp() where id=$1")
        .bind(id).bind(until).execute(&mut *conn).await?;
    let slot = queue.slot()?;
    queue.save(conn, &slot, None, correlation_id).await?;
    release_held_notifications_in_tx(conn, id, now).await?;
    append(
        conn,
        id,
        "crunch_changed",
        None,
        json!({"enabled":crunch,"resume_pending":resume_pending,"reserve_override_until":wire(until)}),
        correlation_id,
    )
    .await?;
    Ok(SpendOutcome::Continued)
}

/// «Продолжить при сбросе»: обычная пауза лимита становится таким же удержанием,
/// `resume_pending` и заданием пробуждения, какие создал бы «кранч», но одноразово.
pub async fn resume_at_reset(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    key: &str,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<ResumeAtResetOutcome, CrunchError> {
    let request = json!({"conversation_id": conversation_id});
    let config = config.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "resume_at_reset",
        &request,
        Some(conversation_id),
        move |conn| {
            Box::pin(resume_at_reset_in_tx(
                conn,
                owner_id,
                conversation_id,
                config.clone(),
                now,
                correlation_id,
            ))
        },
    )
    .await?;
    Ok(outcome.value)
}

async fn resume_at_reset_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    config: LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<ResumeAtResetOutcome, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if found.is_none() {
        return Err(CrunchError::NotFound);
    }
    // Провайдера берём из паузы без блокировки, чтобы порядок блокировок остался
    // «строка провайдера, очередь»: его держат приём лимитов и пробуждение.
    let pauses: Option<Json<Vec<PauseReason>>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let pause = pauses.and_then(|p| {
        p.0.into_iter().find_map(|reason| match reason {
            PauseReason::LimitReached {
                provider: Some(provider),
                account,
                window: Some(window),
                unmetered,
                ..
            } if window_from_wire(&window).is_some() => {
                Some((provider, account, window, unmetered))
            }
            _ => None,
        })
    });
    let Some((provider, account, window, unmetered)) = pause else {
        // Повтор после уже взведённого одноразового продолжения не ошибка.
        let armed: bool = sqlx::query_scalar(
            "select exists(select 1 from scheduled_jobs where conversation_id=$1 and kind='wake'
               and state='pending' and payload->>'one_shot'='true')",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        return Ok(if armed {
            ResumeAtResetOutcome::AlreadyArmed
        } else {
            return Err(CrunchError::InvalidState);
        });
    };
    limits::lock_provider(conn, &provider, &account).await?;
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(CrunchError::NotFound)?;
    let Some(position) = queue.pause_reasons.0.iter().position(|reason| {
        matches!(reason, PauseReason::LimitReached { provider: Some(p), account: a, window: Some(w), .. }
            if p == &provider && a == &account && w == &window)
    }) else {
        return Err(CrunchError::InvalidState);
    };
    let PauseReason::LimitReached { resets_at, .. } = queue.pause_reasons.0.remove(position) else {
        return Err(CrunchError::InvalidState);
    };
    let Some(window) = window_from_wire(&window) else {
        return Err(CrunchError::InvalidState);
    };
    let pending = !queue.pause_reasons.0.contains(&PauseReason::UserStop);
    hold_quota_core_in_tx(
        conn,
        owner_id,
        id,
        &mut queue,
        &provider,
        &account,
        window,
        resets_at,
        pending,
        true,
        unmetered,
        None,
        &config,
        now,
        correlation_id,
    )
    .await?;
    Ok(ResumeAtResetOutcome::Armed)
}

/// «Не продолжать»: одноразовое пробуждение отменяется, а обычная пауза лимита возвращается.
pub async fn cancel_resume_at_reset(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    key: &str,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<CancelResumeOutcome, CrunchError> {
    let request = json!({"conversation_id": conversation_id});
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "cancel_resume_at_reset",
        &request,
        Some(conversation_id),
        move |conn| {
            Box::pin(cancel_resume_at_reset_in_tx(
                conn,
                owner_id,
                conversation_id,
                now,
                correlation_id,
            ))
        },
    )
    .await?;
    Ok(outcome.value)
}

async fn cancel_resume_at_reset_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    _now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<CancelResumeOutcome, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if found.is_none() {
        return Err(CrunchError::NotFound);
    }
    let job: Option<(Uuid, Value)> = sqlx::query_as(
        "select id,payload from scheduled_jobs where conversation_id=$1 and kind='wake'
           and state='pending' and payload->>'one_shot'='true'
         order by created_at desc,id desc limit 1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((job_id, payload)) = job else {
        return Ok(CancelResumeOutcome::NotPending);
    };
    let payload: WakePayload =
        serde_json::from_value(payload).map_err(|_| CrunchError::InvalidState)?;
    let Some(window) = window_from_wire(&payload.window) else {
        return Ok(CancelResumeOutcome::NotPending);
    };
    if !limits::known_provider(&payload.provider)
        || !canterlot_proto::limits::valid_account(&payload.account)
    {
        return Ok(CancelResumeOutcome::NotPending);
    }
    limits::lock_provider(conn, &payload.provider, &payload.account).await?;
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(CrunchError::NotFound)?;
    let cancelled: Option<Uuid> =
        sqlx::query_scalar("update scheduled_jobs set state='cancelled',updated_at=clock_timestamp() where id=$1 and state='pending' returning id")
            .bind(job_id)
            .fetch_optional(&mut *conn)
            .await?;
    if cancelled.is_none() {
        return Ok(CancelResumeOutcome::NotPending);
    }
    let Some(position) = queue
        .hold_reasons
        .0
        .iter()
        .position(|hold| is_quota(hold, &payload.provider, &payload.account, window.as_str()))
    else {
        return Ok(CancelResumeOutcome::NotPending);
    };
    let unmetered = matches!(
        queue.hold_reasons.0.remove(position),
        HoldReason::QuotaExhausted {
            unmetered: true,
            ..
        }
    );
    let pause = PauseReason::LimitReached {
        provider: Some(payload.provider.clone()),
        account: payload.account.clone(),
        window: Some(window.as_str().into()),
        resets_at: payload.resets_at,
        unmetered,
        model: None,
    };
    if !queue.pause_reasons.0.contains(&pause) {
        queue.pause_reasons.0.push(pause);
    }
    sqlx::query("update conversations set resume_pending=false,resume_pending_until=null,updated_at=clock_timestamp() where id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    let slot = queue.slot()?;
    queue.save(conn, &slot, None, correlation_id).await?;
    let enabled: bool = sqlx::query_scalar("select crunch_enabled from conversations where id=$1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    append(
        conn,
        id,
        "crunch_changed",
        None,
        json!({"enabled":enabled,"resume_pending":false,"reserve_override_until":null}),
        correlation_id,
    )
    .await?;
    Ok(CancelResumeOutcome::Cancelled)
}

/// Чем закончилась просьба об опросе лимитов провайдера.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollRequest {
    Sent,
    /// Недавно уже просили: повтор раньше `min_interval` не уходит.
    Throttled,
    /// Нет доступной машины провайдера с `pilot_v1` и свободным местом в очереди команд.
    NoMachine,
}

/// Просит одну доступную машину провайдера с `pilot_v1` опросить лимиты; вызывается только после commit.
pub async fn request_poll(
    pool: &PgPool,
    registry: &Registry,
    provider: &str,
    account: &str,
    min_interval: Duration,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(
        request_poll_outcome(pool, registry, provider, account, min_interval, false, now).await?
            == PollRequest::Sent,
    )
}

/// Опрос идёт только на подключённую машину, чей харнесс провайдера держит эту
/// учётную запись: чужая подписка по ней не прочитается.
pub async fn request_poll_outcome(
    pool: &PgPool,
    registry: &Registry,
    provider: &str,
    account: &str,
    min_interval: Duration,
    owner_refresh: bool,
    now: DateTime<Utc>,
) -> Result<PollRequest, sqlx::Error> {
    let machines =
        limits::offering_machines(&mut *pool.acquire().await?, provider, account).await?;
    let Some(sender) = machines
        .into_iter()
        .filter(|m| {
            registry.has_capability(*m, CAPABILITY_PILOT_V1)
                && registry.availability(*m) == Availability::Available
        })
        .find_map(|m| registry.command_sender(m))
    else {
        return Ok(PollRequest::NoMachine);
    };
    let Ok(permit) = sender.try_reserve() else {
        return Ok(PollRequest::NoMachine);
    };
    let claimed: Option<String> = sqlx::query_scalar("insert into limit_polls(provider,account,last_requested_at) values($1,$4,$2) on conflict(provider,account) do update set last_requested_at=excluded.last_requested_at where limit_polls.last_requested_at <= $3 returning provider")
        .bind(provider).bind(now).bind(now - delta(min_interval)?).bind(account).fetch_optional(pool).await?;
    if claimed.is_none() {
        return Ok(PollRequest::Throttled);
    }
    permit.send(ControlDown {
        msg: Some(control_down::Msg::PollLimits(PollLimits {
            provider: provider.into(),
            owner_refresh,
            account: account.into(),
        })),
    });
    Ok(PollRequest::Sent)
}

pub(crate) async fn clear_resume_in_tx(
    conn: &mut PgConnection,
    id: Uuid,
    expired_at: Option<DateTime<Utc>>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let changed: Option<(bool, Option<DateTime<Utc>>)> = sqlx::query_as("update conversations set resume_pending=false,resume_pending_until=null where id=$1 and resume_pending and ($2::timestamptz is null or resume_pending_until <= $2) returning crunch_enabled,reserve_override_until")
        .bind(id).bind(expired_at).fetch_optional(&mut *conn).await?;
    if let Some((enabled, until)) = changed {
        append(conn,id,"crunch_changed",None,json!({"enabled":enabled,"resume_pending":false,"reserve_override_until":until.map(wire)}),correlation_id).await?;
    }
    Ok(())
}

pub(crate) async fn expire_pending(pool: &PgPool, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from conversations where resume_pending and resume_pending_until <= $1 order by id").bind(now).fetch_all(pool).await?;
    for id in ids {
        crate::db::in_tx(pool, move |conn| {
            Box::pin(async move {
                let locked: Option<Uuid> = sqlx::query_scalar("select conversation_id from queue_state where conversation_id=$1 for update skip locked").bind(id).fetch_optional(&mut *conn).await?;
                if locked.is_some() {
                    clear_resume_in_tx(&mut *conn, id, Some(now), Uuid::now_v7()).await?;
                }
                Ok::<_, sqlx::Error>(())
            })
        })
        .await?;
    }
    Ok(())
}
