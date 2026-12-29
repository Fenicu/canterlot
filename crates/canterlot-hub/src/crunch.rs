//! Правила лимитов подписки (pilot.md §8) поверх хранения `limits`: удержания «кранча»,
//! недельный резерв, пробуждение после подтверждённого сброса, переопределение владельцем и опрос.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    time::Duration,
};

use canterlot_proto::{harness, worker::v1::LimitReached};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, types::Json};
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
    quota_identity::{BindingIdentity, BindingTarget, QuotaIdentity, QuotaPair, QuotaSnapshot},
    quota_store::{
        DispatchAssignment, EpisodeKind, GrantValidation, ReserveGrantRequest, WakeCheck,
        WakeEpochCheck, WakeRecheckRequest, bump_hold_epoch_in_tx, ensure_active_episode_in_tx,
        grant_reserve_in_tx, record_wake_epoch_in_tx, record_wake_recheck_in_tx,
        rotate_conversation_generation_in_tx, sync_conversation_generation_in_tx,
        validate_current_episode_in_tx, validate_reserve_grant_in_tx, validate_wake_recheck_in_tx,
        wake_epoch_matches_current_in_tx, wake_epoch_matches_current_with_legacy_in_tx,
        wake_recheck_in_tx,
    },
    scheduler::ClaimedJob,
    session::Registry,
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
    crate::quota_store::weekly_reason_key(provider, account)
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
/// Окно относится к фактически расходующей модели: отдельное окно Fable не
/// блокирует Opus/Sonnet на той же паре. Неизвестное окно и неизвестная модель
/// считаются применимыми.
pub(crate) fn window_applies_to_model(window: Window, model: &str) -> bool {
    window != Window::WeeklyFable
        || model.is_empty()
        || crate::session_tools::routing::is_fable_model(model)
}

/// Строковая форма того же правила для удержаний и пауз из очереди.
pub(crate) fn window_text_applies_to_model(window: &str, model: &str) -> bool {
    window_from_wire(window).is_none_or(|window| window_applies_to_model(window, model))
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

/// Удержание лимита той же эффективной пары. Старый текстовый факт Pi Kimi
/// сохраняет прежнюю метку `pi`, но принадлежит паре `kimi` под тем же аккаунтом.
pub(crate) fn quota_hold_matches_pair(
    provider: &str,
    account: &str,
    pair: &QuotaPair,
    harness: &str,
) -> bool {
    if account != pair.account {
        return false;
    }
    provider == pair.subscription
        || (pair.subscription == "kimi"
            && provider == "pi"
            && canterlot_proto::harness::provider_of(harness) == Some("pi"))
}

pub(crate) fn weekly_hold_matches_pair(provider: &str, account: &str, pair: &QuotaPair) -> bool {
    provider == pair.subscription && account == pair.account
}

pub(crate) fn pause_matches_pair(
    pause: &PauseReason,
    pair: &QuotaPair,
    harness: &str,
) -> Option<bool> {
    match pause {
        PauseReason::LimitReached {
            provider: Some(provider),
            account,
            unmetered,
            ..
        } => {
            if *unmetered {
                return Some(false);
            }
            Some(quota_hold_matches_pair(provider, account, pair, harness))
        }
        _ => None,
    }
}

/// Разрешение владельца тратить резерв: типизированное разрешение проверяется по
/// текущему эпизоду и привязке. Старый голый срок не оживляется после смены
/// привязки или правила: он действует только при полном отсутствии истории grants.
pub(crate) async fn reserve_override_active_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    pair: &QuotaPair,
    binding: &BindingIdentity,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    match validate_reserve_grant_in_tx(&mut *conn, owner_id, conversation_id, pair, binding, now)
        .await?
    {
        GrantValidation::Active(_) => Ok(true),
        GrantValidation::Stale { .. } | GrantValidation::Missing => Ok(false),
    }
}

/// Типизированная нативная привязка для старого однопровайдерного разговора без
/// модели. Многопровайдерные харнессы и неподтверждённая ожидающая модель сюда не
/// попадают: их нельзя освобождать догадкой по одной метке.
pub(crate) async fn legacy_native_target_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    delivery: &crate::limits_exemption::ResolvedDelivery,
) -> Result<Option<(Uuid, QuotaPair, BindingIdentity)>, sqlx::Error> {
    let Some(pair) = crate::quota_identity::legacy_native_pair_for_delivery(
        delivery.legacy_unknown(),
        delivery.pending,
        &delivery.harness,
        &delivery.model,
        &delivery.account,
    ) else {
        return Ok(None);
    };
    let Some((owner_id, machine_id)): Option<(Uuid, Uuid)> =
        sqlx::query_as("select owner_id, machine_id from conversations where id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?
    else {
        return Ok(None);
    };
    let Ok(key) = crate::quota_identity::BindingKey::new(
        machine_id,
        &delivery.harness,
        crate::quota_identity::ProviderGroup::Native,
    ) else {
        return Ok(None);
    };
    let generation: i64 = sqlx::query_scalar(
        "select coalesce((select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind='native' and provider_group=''), 0)",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .fetch_one(&mut *conn)
    .await?;
    let override_revision: Option<i64> = sqlx::query_scalar(
        "select revision from quota_binding_overrides
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind='native' and provider_group=''",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(Some((
        owner_id,
        pair,
        BindingIdentity {
            owner_id,
            machine_id,
            harness: delivery.harness.clone(),
            group: crate::quota_identity::ProviderGroup::Native,
            physical_account: delivery.account.clone(),
            generation,
            override_revision,
        },
    )))
}

/// Единый авторитетный срок активного недельного резерва пары с тем же допуском
/// смены окна, что у правила: небольшая поправка наблюдения не открывает новое
/// окно, а реальный сдвиг больше часа берёт новый срок сброса.
pub(crate) async fn reserve_active_reset_in_tx(
    conn: &mut PgConnection,
    pair: &QuotaPair,
) -> Result<(bool, Option<DateTime<Utc>>), sqlx::Error> {
    let row: Option<(bool, Time, Time)> = sqlx::query_as(
        "select weekly_reserve_active, weekly_reserve_resets_at, weekly_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        Some((true, stored, current)) => {
            let new_window = matches!(
                (current, stored),
                (Some(current), Some(stored))
                    if current > stored + TimeDelta::hours(1)
            );
            let resets_at = if new_window {
                current.or(stored)
            } else {
                stored.or(current)
            };
            (true, resets_at)
        }
        _ => (false, None),
    })
}

/// Маркер занятой пары при сверке модели под очередью. Ожидание строки пары под
/// очередью запрещено (правило держит её раньше очередей), поэтому вызывающий
/// получает временный отказ и повторяет транзакцию целиком.
pub(crate) const MODEL_PAIR_BUSY: &str = "model fallback pair is busy";
/// Маркер несогласованного снимка владельца после ограниченного числа повторов.
pub(crate) const MODEL_SNAPSHOT_BUSY: &str = "model fallback snapshot is busy";
/// Маркер дрейфа проверенного набора разговоров/пар при записи привязки.
pub(crate) const BINDING_SCOPE_BUSY: &str = "binding reconcile scope is busy";

/// Выбрать первый согласованный снимок из ограниченной серии чтений; пустая серия
/// означает, что страж менялся на каждом чтении и транзакцию нужно повторить.
fn finish_snapshot_rereads<T>(
    reads: impl IntoIterator<Item = Option<T>>,
) -> Result<T, sqlx::Error> {
    reads
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| sqlx::Error::Protocol(MODEL_SNAPSHOT_BUSY.to_owned()))
}

async fn try_lock_binding_group_advisory_shared_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    group: &crate::quota_identity::ProviderGroup,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select pg_try_advisory_xact_lock_shared(hashtextextended(
            'canterlot:binding-group:' || $1::text || ':' || $2::text || ':' || $3 || ':' || $4 || ':' || $5, 0))",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(harness)
    .bind(group.kind())
    .bind(group.value())
    .fetch_one(&mut *conn)
    .await
}

pub(crate) async fn lock_binding_group_advisory_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    group: &crate::quota_identity::ProviderGroup,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended(
            'canterlot:binding-group:' || $1::text || ':' || $2::text || ':' || $3 || ':' || $4 || ':' || $5, 0))",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(harness)
    .bind(group.kind())
    .bind(group.value())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Немедленный замок пары для смены/отката модели под уже взятой очередью:
/// существующая строка берётся `for share nowait`, отсутствующая не создаётся, но
/// сериализует первое наблюдение через тот же per-pair advisory. Для групп без пары
/// (явно вне подписки или старая неопределённость) тем же способом берётся
/// advisory группы привязки. Занятость — маркер временного повтора без обратного
/// ожидания.
pub(crate) async fn guard_model_fallback_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    delivery: &crate::limits_exemption::ResolvedDelivery,
) -> Result<(), sqlx::Error> {
    // Порядок тот же, что у писателя привязки: сначала строка/пара, затем общий
    // замок группы. Все замки неблокирующие: под очередью ждать нельзя.
    if let Some(pair) = delivery.pair() {
        let locked = sqlx::query_scalar::<_, String>(
            "select provider from provider_limits
              where provider=$1 and account=$2 for share nowait",
        )
        .bind(&pair.subscription)
        .bind(&pair.account)
        .fetch_optional(&mut *conn)
        .await;
        match locked {
            Ok(Some(_)) => {}
            Ok(None) => {
                if !crate::limits::try_lock_limit_pair_advisory_in_tx(
                    &mut *conn,
                    owner_id,
                    &pair.subscription,
                    &pair.account,
                )
                .await?
                {
                    return Err(sqlx::Error::Protocol(MODEL_PAIR_BUSY.to_owned()));
                }
            }
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => {
                return Err(sqlx::Error::Protocol(MODEL_PAIR_BUSY.to_owned()));
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(group) = delivery_binding_group(delivery)
        && !try_lock_binding_group_advisory_shared_in_tx(
            &mut *conn,
            owner_id,
            machine_id,
            &delivery.harness,
            &group,
        )
        .await?
    {
        return Err(sqlx::Error::Protocol(MODEL_PAIR_BUSY.to_owned()));
    }
    Ok(())
}

/// Удержания резерва для ещё не начатого/возобновляемого разговора по его
/// эффективной паре. Устаревшая пара не возвращает резерв разговору вне подписки.
pub(crate) async fn initial_holds_for_delivery_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    delivery: &crate::limits_exemption::ResolvedDelivery,
    now: DateTime<Utc>,
) -> Result<Vec<HoldReason>, sqlx::Error> {
    match &delivery.identity {
        QuotaIdentity::Subscription { pair, .. } => {
            let Some(subscription) = subscription_registry::by_id(&pair.subscription) else {
                return Ok(Vec::new());
            };
            if !subscription.windows.contains(&Window::Weekly) {
                return Ok(Vec::new());
            }
            let Some(binding) = delivery.binding() else {
                return Ok(Vec::new());
            };
            let (active, resets_at) = reserve_active_reset_in_tx(&mut *conn, pair).await?;
            if !active {
                return Ok(Vec::new());
            }
            if reserve_override_active_in_tx(
                &mut *conn,
                owner_id,
                conversation_id,
                pair,
                binding,
                now,
            )
            .await?
            {
                return Ok(Vec::new());
            }
            Ok(vec![HoldReason::WeeklyReserve {
                provider: pair.subscription.clone(),
                account: pair.account.clone(),
                resets_at,
            }])
        }
        QuotaIdentity::LegacyUnknown { .. } => {
            if let Some((owner, pair, binding)) =
                legacy_native_target_in_tx(conn, conversation_id, delivery).await?
                && owner == owner_id
                && reserve_override_active_in_tx(
                    conn,
                    owner_id,
                    conversation_id,
                    &pair,
                    &binding,
                    now,
                )
                .await?
            {
                return Ok(Vec::new());
            }
            let Some(provider) = canterlot_proto::harness::provider_of(&delivery.harness) else {
                return Ok(Vec::new());
            };
            initial_holds_in_tx(conn, provider, &delivery.account).await
        }
        _ => Ok(Vec::new()),
    }
}

pub(crate) struct ClaimQuotaContext<'a> {
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub command_id: Uuid,
    pub dispatch_attempt: i32,
    pub machine_id: Uuid,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    pub harness: &'a str,
    pub sent_model: &'a str,
    pub pending: bool,
    pub queue: &'a LockedQueue,
    pub snapshot: &'a QuotaSnapshot,
    pub now: DateTime<Utc>,
}

pub(crate) enum ClaimQuotaDecision {
    Allow {
        assignment: Option<Box<DispatchAssignment>>,
    },
    Blocked {
        reason: &'static str,
        hold: Option<HoldReason>,
    },
}

/// Решение о первом захвате команды выдачи: под очередью только чтения и снимок
/// владельца, без новых блокирующих замков пар. Резерв, удержание или конфликт
/// возвращают тот же ввод в очередь, а не отправляют его воркеру.
pub(crate) async fn decide_claim_in_tx(
    conn: &mut PgConnection,
    context: &ClaimQuotaContext<'_>,
) -> Result<ClaimQuotaDecision, sqlx::Error> {
    let delivery = crate::limits_exemption::resolve_command_from_snapshot(
        context.snapshot,
        context.owner_id,
        context.machine_id,
        context.harness,
        context.sent_model,
        context.pending,
    );
    let holds = &context.queue.hold_reasons.0;
    // Замороженная выдача обязана совпадать с текущей эффективной доставкой под
    // очередью: иначе новое разрешение другой модели допустило бы старый payload.
    // Отказ без удержания возвращает тот же ввод на новую попытку с актуальными
    // настройками, не теряя действующее разрешение.
    let current = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
        &mut *conn,
        context.snapshot,
        context.conversation_id,
    )
    .await?;
    let Some(current) = current else {
        return Ok(ClaimQuotaDecision::Blocked {
            reason: "delivery_changed",
            hold: None,
        });
    };
    if delivery_signature(&delivery) != delivery_signature(&current) {
        return Ok(ClaimQuotaDecision::Blocked {
            reason: "delivery_changed",
            hold: None,
        });
    }
    // Ожидающая смена выбранной модели больше не подтверждена каталогом: это не
    // старый неизвестный id, а негодная заявка. Возвращаем ввод на перепроверку,
    // чтобы следующая попытка проверила фактический фолбэк, а не шла мимо квоты.
    if matches!(
        delivery.evidence(),
        crate::quota_identity::ModelEvidence::PendingUnlisted
    ) && matches!(&delivery.identity, QuotaIdentity::LegacyUnknown { .. })
    {
        return Ok(ClaimQuotaDecision::Blocked {
            reason: "model_unlisted",
            hold: None,
        });
    }
    match &delivery.identity {
        QuotaIdentity::Conflict { .. } => Ok(ClaimQuotaDecision::Blocked {
            reason: "binding_conflict",
            hold: None,
        }),
        QuotaIdentity::Outside { .. } => {
            if let Some(hold) = holds.iter().find(|hold| {
                matches!(
                    hold,
                    HoldReason::QuotaExhausted {
                        unmetered: true,
                        ..
                    }
                )
            }) {
                return Ok(ClaimQuotaDecision::Blocked {
                    reason: "quota_hold",
                    hold: Some(hold.clone()),
                });
            }
            let Some(binding) = delivery.binding().cloned() else {
                return Ok(ClaimQuotaDecision::Blocked {
                    reason: "binding_conflict",
                    hold: None,
                });
            };
            Ok(ClaimQuotaDecision::Allow {
                assignment: Some(Box::new(DispatchAssignment {
                    owner_id: context.owner_id,
                    command_id: context.command_id,
                    dispatch_attempt: context.dispatch_attempt,
                    conversation_id: context.conversation_id,
                    machine_id: context.machine_id,
                    execution_id: context.execution_id,
                    execution_generation: context.execution_generation,
                    harness: delivery.harness.clone(),
                    group: binding.group.clone(),
                    physical_account: binding.physical_account.clone(),
                    sent_model: delivery.model.clone(),
                    model_evidence: delivery.evidence(),
                    target: BindingTarget::Outside,
                    binding,
                    config_generation: context.snapshot.config_generation,
                    episode_id: None,
                })),
            })
        }
        QuotaIdentity::Subscription { pair, .. } => {
            if let Some(hold) = holds.iter().find(|hold| match hold {
                HoldReason::QuotaExhausted {
                    provider,
                    account,
                    window,
                    unmetered: false,
                    ..
                } => {
                    quota_hold_matches_pair(provider, account, pair, context.harness)
                        && window_text_applies_to_model(window, &delivery.model)
                }
                HoldReason::WeeklyReserve {
                    provider, account, ..
                } => weekly_hold_matches_pair(provider, account, pair),
                _ => false,
            }) {
                return Ok(ClaimQuotaDecision::Blocked {
                    reason: "quota_hold",
                    hold: Some(hold.clone()),
                });
            }
            let Some(binding) = delivery.binding().cloned() else {
                return Ok(ClaimQuotaDecision::Blocked {
                    reason: "binding_conflict",
                    hold: None,
                });
            };
            let subscription = subscription_registry::by_id(&pair.subscription);
            let weekly_allowed = subscription
                .is_some_and(|subscription| subscription.windows.contains(&Window::Weekly));
            if weekly_allowed {
                let (active, resets_at) = reserve_active_reset_in_tx(&mut *conn, pair).await?;
                if active {
                    let overridden = reserve_override_active_in_tx(
                        &mut *conn,
                        context.owner_id,
                        context.conversation_id,
                        pair,
                        &binding,
                        context.now,
                    )
                    .await?;
                    if !overridden {
                        return Ok(ClaimQuotaDecision::Blocked {
                            reason: "quota_hold",
                            hold: Some(HoldReason::WeeklyReserve {
                                provider: pair.subscription.clone(),
                                account: pair.account.clone(),
                                resets_at,
                            }),
                        });
                    }
                    // Разрешение резерва не обходит полное окно фактически
                    // отправляемой модели; без разрешения действует обычное
                    // недельное удержание, а не новый численный стоп.
                    if let Some(subscription) = subscription
                        && pair_full_quota_in_tx(
                            &mut *conn,
                            pair,
                            subscription.windows,
                            &delivery.model,
                            context.now,
                        )
                        .await?
                    {
                        return Ok(ClaimQuotaDecision::Blocked {
                            reason: "quota_hold",
                            hold: None,
                        });
                    }
                }
            }
            Ok(ClaimQuotaDecision::Allow {
                assignment: Some(Box::new(DispatchAssignment {
                    owner_id: context.owner_id,
                    command_id: context.command_id,
                    dispatch_attempt: context.dispatch_attempt,
                    conversation_id: context.conversation_id,
                    machine_id: context.machine_id,
                    execution_id: context.execution_id,
                    execution_generation: context.execution_generation,
                    harness: delivery.harness.clone(),
                    group: binding.group.clone(),
                    physical_account: binding.physical_account.clone(),
                    sent_model: delivery.model.clone(),
                    model_evidence: delivery.evidence(),
                    target: BindingTarget::Pair((*pair).clone()),
                    binding,
                    config_generation: context.snapshot.config_generation,
                    episode_id: None,
                })),
            })
        }
        QuotaIdentity::LegacyUnknown { .. } => {
            let Some(provider) = canterlot_proto::harness::provider_of(context.harness) else {
                return Ok(ClaimQuotaDecision::Allow { assignment: None });
            };
            let account = &delivery.account;
            if let Some(hold) = holds.iter().find(|hold| match hold {
                HoldReason::QuotaExhausted {
                    provider: p,
                    account: a,
                    window,
                    unmetered: false,
                    ..
                } => {
                    p == provider
                        && a == account
                        && window_text_applies_to_model(window, &delivery.model)
                }
                HoldReason::WeeklyReserve {
                    provider: p,
                    account: a,
                    ..
                } => p == provider && a == account,
                _ => false,
            }) {
                return Ok(ClaimQuotaDecision::Blocked {
                    reason: "quota_hold",
                    hold: Some(hold.clone()),
                });
            }
            let overridden =
                match legacy_native_target_in_tx(&mut *conn, context.conversation_id, &delivery)
                    .await?
                {
                    Some((owner, pair, binding)) if owner == context.owner_id => {
                        reserve_override_active_in_tx(
                            &mut *conn,
                            owner,
                            context.conversation_id,
                            &pair,
                            &binding,
                            context.now,
                        )
                        .await?
                    }
                    _ => false,
                };
            let pair = QuotaPair::new(provider, account.clone()).ok();
            let (active, resets_at) = match &pair {
                Some(pair) => reserve_active_reset_in_tx(&mut *conn, pair).await?,
                None => (false, None),
            };
            if active {
                if !overridden {
                    return Ok(ClaimQuotaDecision::Blocked {
                        reason: "quota_hold",
                        hold: Some(HoldReason::WeeklyReserve {
                            provider: provider.to_owned(),
                            account: account.clone(),
                            resets_at,
                        }),
                    });
                }
                if let Some(pair) = &pair
                    && let Some(subscription) = subscription_registry::by_id(&pair.subscription)
                    && pair_full_quota_in_tx(
                        &mut *conn,
                        pair,
                        subscription.windows,
                        &delivery.model,
                        context.now,
                    )
                    .await?
                {
                    return Ok(ClaimQuotaDecision::Blocked {
                        reason: "quota_hold",
                        hold: None,
                    });
                }
            }
            Ok(ClaimQuotaDecision::Allow { assignment: None })
        }
    }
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
        "with ready as (
           select id from scheduled_jobs
            where conversation_id=$1 and kind='session_task' and state='pending'
              and run_at>$2 and payload->>'action' in ('event','note')
            order by id for update skip locked
         )
         update scheduled_jobs j set run_at=$2, updated_at=clock_timestamp()
           from ready where j.id=ready.id",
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
#[allow(clippy::too_many_arguments)]
async fn schedule_wake(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    hold_key: &str,
    run_at: DateTime<Utc>,
    payload: &Value,
    reschedule: bool,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let pending: Option<Uuid> = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'=$2
          order by created_at desc, id desc limit 1
          for update skip locked",
    )
    .bind(conversation_id)
    .bind(hold_key)
    .fetch_optional(&mut *conn)
    .await?;
    let job_id = if let Some(id) = pending {
        if reschedule {
            sqlx::query(
                "update scheduled_jobs
                    set run_at=$2, attempts=0, failures=0, payload=$3,
                        updated_at=clock_timestamp()
                  where id=$1",
            )
            .bind(id)
            .bind(run_at)
            .bind(payload)
            .execute(&mut *conn)
            .await?;
        }
        id
    } else {
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
             values($1,'wake',$2,$3,$4,$5)",
        )
        .bind(id)
        .bind(owner_id)
        .bind(conversation_id)
        .bind(run_at)
        .bind(payload)
        .execute(&mut *conn)
        .await?;
        id
    };
    record_wake_epoch_in_tx(conn, owner_id, conversation_id, job_id, hold_key, now).await?;
    Ok(job_id)
}

/// Привязка нового удержания/пробуждения к паре и эпизоду. Старые факты без
/// доказанной привязки идут прежним путём без этой записи.
#[derive(Clone, Debug)]
pub(crate) struct QuotaEpisodeBinding {
    pub pair: QuotaPair,
    pub binding: BindingIdentity,
    pub episode_id: Uuid,
    pub episode_kind: EpisodeKind,
    pub window: Window,
}

#[allow(clippy::too_many_arguments)]
async fn schedule_quota_wake(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    hold_key: &str,
    run_at: DateTime<Utc>,
    payload: &Value,
    reschedule: bool,
    context: &QuotaEpisodeBinding,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'=$2
          order by created_at desc, id desc limit 1
          for update skip locked",
    )
    .bind(conversation_id)
    .bind(hold_key)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = existing {
        let recheck = wake_recheck_in_tx(&mut *conn, id).await?;
        let same_recheck = recheck.as_ref().is_some_and(|recheck| {
            recheck.pair == context.pair
                && recheck.episode_id == context.episode_id
                && recheck.binding == context.binding
                && recheck.episode_kind == context.episode_kind
                && recheck.window == context.window
        });
        let same_epoch = matches!(
            wake_epoch_matches_current_in_tx(&mut *conn, owner_id, conversation_id, id, hold_key)
                .await?,
            WakeEpochCheck::Current | WakeEpochCheck::NotRecorded
        );
        if same_recheck && same_epoch {
            if reschedule {
                sqlx::query(
                    "update scheduled_jobs
                        set run_at=$2, attempts=0, failures=0, payload=$3,
                            updated_at=clock_timestamp()
                      where id=$1",
                )
                .bind(id)
                .bind(run_at)
                .bind(payload)
                .execute(&mut *conn)
                .await?;
            }
            record_wake_epoch_in_tx(conn, owner_id, conversation_id, id, hold_key, now).await?;
            return Ok(id);
        }
        // Прежнее пробуждение относилось к другому эпизоду/привязке/эпохе: его нельзя
        // переписать, не воскресив старую работу. Гасим и заводим новое.
        sqlx::query(
            "update scheduled_jobs
                set state='cancelled', result='{\"reason\":\"binding_changed\"}'::jsonb,
                    updated_at=clock_timestamp()
              where id=$1 and state='pending'",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }
    let job_id = schedule_wake(
        conn,
        owner_id,
        conversation_id,
        hold_key,
        run_at,
        payload,
        true,
        now,
    )
    .await?;
    let request = WakeRecheckRequest {
        job_id,
        conversation_id,
        pair: &context.pair,
        episode_kind: context.episode_kind,
        window: context.window,
        episode_id: context.episode_id,
        binding: &context.binding,
        now,
    };
    match record_wake_recheck_in_tx(conn, owner_id, &request).await {
        Ok(_) => Ok(job_id),
        Err(crate::quota_store::QuotaStoreError::Db(error)) => Err(error),
        Err(error) => Err(sqlx::Error::Protocol(format!(
            "wake recheck rejected: {error}"
        ))),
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
        None,
    )
    .await?;
    limits::limit_reached_event(conn, run, provider, window, resets_at, None, correlation_id)
        .await?;
    Ok(effect)
}

/// Новое удержание по неизменяемому назначению выдачи: провайдер и метка берутся
/// из разрешённой пары, а пробуждение привязывается к активному эпизоду и привязке.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn hold_quota_assigned_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    run: &ExecutionRef,
    provider: &str,
    account: &str,
    window: Window,
    resets_at: Option<DateTime<Utc>>,
    owner_stopped: bool,
    unmetered: bool,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    context: Option<QuotaEpisodeBinding>,
) -> Result<LimitReachedEffect, sqlx::Error> {
    let mut queue: LockedQueue = sqlx::query_as("select q.* from queue_state q join conversations c on c.id=q.conversation_id join executions e on e.conversation_id=c.id where e.id=$1 and c.id=$2 and c.machine_id=$3 for update of q")
        .bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_one(&mut *conn).await?;
    let pending = !owner_stopped && !queue.pause_reasons.0.contains(&PauseReason::UserStop);
    hold_quota_core_in_tx(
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
        context.as_ref(),
    )
    .await
}

/// Подписка, которую тратит подтверждённая модель разговора под учётной записью
/// `account`. Единственный определитель — `quota_identity` по снимку владельца.
async fn conversation_subscription_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    account: &str,
) -> Result<Option<&'static subscription_registry::Subscription>, sqlx::Error> {
    let Some(delivery) =
        crate::limits_exemption::confirmed_resolved_in_tx(conn, conversation_id).await?
    else {
        return Ok(None);
    };
    let Some(pair) = delivery.pair() else {
        return Ok(None);
    };
    if pair.account != account {
        return Ok(None);
    }
    Ok(subscription_registry::by_id(&pair.subscription))
}

/// Конец окна пары без факта: самый поздний сброс исчерпанного окна подписки или
/// сброс окна самого факта. Неделя Kimi не синтезируется.
pub(crate) async fn pair_reset_in_tx(
    conn: &mut PgConnection,
    pair: &QuotaPair,
    window: Window,
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    if let Some(at) = resets_at {
        return Ok(Some(at));
    }
    let Some(subscription) = subscription_registry::by_id(&pair.subscription) else {
        return Ok(None);
    };
    if !subscription.windows.contains(&window) {
        return Ok(None);
    }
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
    let stored: Option<StoredWindows> = sqlx::query_as(
        "select five_hour_used_permille,five_hour_resets_at,
                weekly_used_permille,weekly_resets_at,
                monthly_used_permille,monthly_resets_at,
                weekly_fable_used_permille,weekly_fable_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(stored) = stored else {
        return Ok(None);
    };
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
    let Some(subscription) =
        conversation_subscription_in_tx(conn, conversation_id, account).await?
    else {
        return Ok(None);
    };
    let pair = QuotaPair {
        subscription: subscription.id.to_owned(),
        account: account.to_owned(),
    };
    pair_reset_in_tx(conn, &pair, window, None, now).await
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
    episode: Option<&QuotaEpisodeBinding>,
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
        sqlx::query_scalar("update conversations set resume_pending=true,resume_pending_until=case when $3 or not resume_pending then $2 else coalesce(resume_pending_until,$2) end,resume_intent_generation=resume_intent_generation+case when $3 and resume_pending then 1 else 0 end where id=$1 returning resume_pending")
            .bind(conversation_id).bind(expires).bind(moved).fetch_one(&mut *conn).await?
    } else {
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?
    };
    let hold_key = quota_key(provider, account, window.as_str());
    if moved {
        bump_hold_epoch_in_tx(conn, owner_id, conversation_id, &hold_key, now).await?;
    }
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
    let wake_job = match episode {
        Some(context) => {
            schedule_quota_wake(
                conn,
                owner_id,
                conversation_id,
                &hold_key,
                wake_at + delta(config.reset_grace)?,
                &payload,
                moved,
                context,
                now,
            )
            .await?
        }
        None => {
            schedule_wake(
                conn,
                owner_id,
                conversation_id,
                &hold_key,
                wake_at + delta(config.reset_grace)?,
                &payload,
                moved,
                now,
            )
            .await?
        }
    };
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
    let Ok(pair) = QuotaPair::new(provider, account) else {
        return Ok(Vec::new());
    };
    let (active, resets_at) = reserve_active_reset_in_tx(conn, &pair).await?;
    if !active {
        return Ok(Vec::new());
    }
    Ok(vec![HoldReason::WeeklyReserve {
        provider: provider.into(),
        account: account.into(),
        resets_at,
    }])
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
        let protected = crate::quota_lifecycle::manual_pi_pause_keys_in_tx(
            &mut *conn,
            id,
            &queue.pause_reasons.0,
        )
        .await?;
        queue.pause_reasons.0.retain(|pause| {
            if crate::quota_lifecycle::is_manual_pi_pause(pause, &protected) {
                return true;
            }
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

pub(crate) fn remove_hold_for_wake_payload(holds: &mut Vec<HoldReason>, payload: &Value) {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let account = payload
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or(canterlot_proto::limits::OWNER_ACCOUNT);
    let window = payload
        .get("window")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reserve_wake = payload
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || payload
            .get("hold_key")
            .and_then(Value::as_str)
            .is_some_and(|key| key.starts_with("weekly:"));
    if reserve_wake {
        holds.retain(|hold| match hold {
            HoldReason::WeeklyReserve {
                provider: p,
                account: a,
                ..
            } => !(p == provider && a == account),
            _ => true,
        });
    } else {
        holds.retain(|hold| match hold {
            HoldReason::QuotaExhausted {
                provider: p,
                account: a,
                window: w,
                ..
            } => !(p == provider && a == account && w == window),
            _ => true,
        });
    }
}

fn legacy_pair_matches_delivery(
    delivery: &crate::limits_exemption::ResolvedDelivery,
    pair: &QuotaPair,
) -> bool {
    delivery.legacy_unknown()
        && delivery.account == pair.account
        && canterlot_proto::harness::provider_of(&delivery.harness)
            == Some(pair.subscription.as_str())
}

/// Старое удержание Pi, которое на самом деле тратит Kimi: физическая метка
/// `pi` в удержании не равна подписке пары, но однозначно её обозначает.
pub(crate) fn legacy_pi_kimi_hold_matches(
    harness: &str,
    pair: &QuotaPair,
    provider: &str,
    account: &str,
    window: &str,
) -> bool {
    provider == "pi"
        && account == pair.account
        && pair.subscription == "kimi"
        && canterlot_proto::harness::provider_of(harness) == Some("pi")
        && window_from_wire(window).is_some()
        && quota_hold_matches_pair(provider, account, pair, harness)
}

/// Проверенная старая нагрузка таймера Pi/Kimi: провайдер `pi`, та же метка
/// учётной записи, окно и ключ удержания совпадают с реально сохранённой парой
/// Kimi. Несовпадающие и чужие таймеры сюда не попадают и не сохраняются.
pub(crate) fn legacy_pi_kimi_wake_proven(
    delivery: &crate::limits_exemption::ResolvedDelivery,
    holds: &[HoldReason],
    payload: &Value,
) -> bool {
    let Some(pair) = delivery.pair() else {
        return false;
    };
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let account = payload
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or(canterlot_proto::limits::OWNER_ACCOUNT);
    let window = payload
        .get("window")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !legacy_pi_kimi_hold_matches(&delivery.harness, pair, provider, account, window) {
        return false;
    }
    let reason_key = wake_reason_key_from_payload(payload);
    if reason_key != quota_key(provider, account, window) {
        return false;
    }
    holds.iter().any(|hold| {
        matches!(
            hold,
            HoldReason::QuotaExhausted {
                provider: p,
                account: a,
                window: w,
                unmetered: false,
                ..
            } if p.as_str() == provider
                && a.as_str() == account
                && w.as_str() == window
                && crate::quota_store::hold_matches_reason_key(hold, &reason_key)
                && quota_hold_matches_pair(p.as_str(), a.as_str(), pair, &delivery.harness)
        )
    })
}

async fn legacy_pi_kimi_wake_proven_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    holds: &[HoldReason],
    payload: &Value,
) -> Result<bool, sqlx::Error> {
    if payload.get("provider").and_then(Value::as_str) != Some("pi") {
        return Ok(false);
    }
    let Some(delivery) =
        crate::limits_exemption::next_resolved_in_tx(&mut *conn, conversation_id).await?
    else {
        return Ok(false);
    };
    Ok(legacy_pi_kimi_wake_proven(&delivery, holds, payload))
}

/// Смена метки в отчёте конкретной машины: чужие машины с той же парой не трогаются.
#[derive(Clone, Debug)]
struct RelabelChange {
    machine_id: Option<Uuid>,
    harness: String,
    old_account: String,
    new_account: String,
}

fn binding_signature(binding: &BindingIdentity) -> String {
    format!(
        "{}:{}:{}:{:?}:{}:{}:{:?}",
        binding.owner_id,
        binding.machine_id,
        binding.harness,
        binding.group,
        binding.physical_account,
        binding.generation,
        binding.override_revision
    )
}

fn reservation_origin(origin: crate::quota_identity::ResolutionOrigin) -> String {
    match origin {
        crate::quota_identity::ResolutionOrigin::Auto => "auto".to_owned(),
        crate::quota_identity::ResolutionOrigin::Manual { revision } => {
            format!("manual:{revision}")
        }
    }
}

/// Группа ключа привязки для доставки: обычная модель или настоящий старый
/// однопровайдерный ход без модели (только его нативная группа).
pub(crate) fn delivery_binding_group(
    delivery: &crate::limits_exemption::ResolvedDelivery,
) -> Option<crate::quota_identity::ProviderGroup> {
    match crate::quota_identity::binding_group_for_model(&delivery.harness, &delivery.model) {
        Ok(group) => Some(group),
        Err(crate::quota_identity::LegacyReason::MissingModel) => {
            crate::quota_identity::legacy_native_group_for_delivery(
                delivery.legacy_unknown(),
                delivery.pending,
                &delivery.harness,
                &delivery.model,
                &delivery.account,
            )
        }
        Err(_) => None,
    }
}

/// Эффективная пара доставки, включая настоящий старый нативный ход без модели.
pub(crate) fn delivery_effective_pair(
    delivery: &crate::limits_exemption::ResolvedDelivery,
) -> Option<QuotaPair> {
    delivery.pair().cloned().or_else(|| {
        crate::quota_identity::legacy_native_pair_for_delivery(
            delivery.legacy_unknown(),
            delivery.pending,
            &delivery.harness,
            &delivery.model,
            &delivery.account,
        )
    })
}

/// Устойчивая эффективная идентичность разговора: модель, цель, привязка и её
/// поколения. Ожидание не входит, поэтому подтверждение той же ожидающей модели
/// не меняет поколение; любая настоящая смена модели, цели или привязки меняет.
pub(crate) fn delivery_signature(delivery: &crate::limits_exemption::ResolvedDelivery) -> String {
    let base = format!(
        "{}|{}|{}",
        delivery.harness, delivery.model, delivery.account
    );
    match &delivery.identity {
        QuotaIdentity::Subscription {
            pair,
            origin,
            identity,
            ..
        } => format!(
            "subscription:{}:{}|{}|{}|{}",
            pair.subscription,
            pair.account,
            reservation_origin(*origin),
            binding_signature(identity),
            base
        ),
        QuotaIdentity::Outside {
            origin, identity, ..
        } => format!(
            "outside|{}|{}|{}",
            reservation_origin(*origin),
            binding_signature(identity),
            base
        ),
        QuotaIdentity::LegacyUnknown { reason, .. } => {
            format!("legacy:{reason:?}|{base}")
        }
        QuotaIdentity::Conflict {
            reason, identity, ..
        } => format!(
            "conflict:{reason:?}|{:?}|{base}",
            identity.as_ref().map(binding_signature)
        ),
    }
}

async fn sync_delivery_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    delivery: &crate::limits_exemption::ResolvedDelivery,
    now: DateTime<Utc>,
) -> Result<(i64, bool), sqlx::Error> {
    sync_conversation_generation_in_tx(
        &mut *conn,
        owner_id,
        conversation_id,
        &delivery_signature(delivery),
        now,
    )
    .await
}

pub(crate) fn wake_reason_key_from_payload(payload: &Value) -> String {
    if let Some(key) = payload
        .get("hold_key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
    {
        return key.to_owned();
    }
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let account = payload
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or(canterlot_proto::limits::OWNER_ACCOUNT);
    let window = payload
        .get("window")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let verified = payload
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if verified {
        weekly_key(provider, account)
    } else {
        quota_key(provider, account, window)
    }
}

/// Сверка удержаний, пауз, пробуждений и разрешений резерва с эффективной парой.
/// Выполняется под уже взятой очередью и без ожидания чужих заданий; возвращает
/// `true`, если очередь изменилась и её нужно сохранить/разбудить.
#[allow(clippy::too_many_arguments)]
async fn reconcile_queue_with_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    machine_id: Uuid,
    queue: &mut LockedQueue,
    delivery: &crate::limits_exemption::ResolvedDelivery,
    now: DateTime<Utc>,
    force_clear: bool,
    relabelled: &[RelabelChange],
) -> Result<bool, sqlx::Error> {
    let harness = delivery.harness.as_str();
    let harness_provider = canterlot_proto::harness::provider_of(harness);
    let pair = delivery.pair();
    let effective_group = delivery_binding_group(delivery);
    let effective_pair = delivery_effective_pair(delivery);
    let conflict = delivery.conflict();
    let relabelled_old = |account: &str| {
        relabelled.iter().any(|change| {
            change
                .machine_id
                .is_none_or(|machine| machine == machine_id)
                && change.harness == harness
                && change.old_account == account
                && change.new_account != account
        })
    };
    let effective_key = delivery_signature(delivery);
    let (_conversation_generation, conversation_changed) = if force_clear {
        rotate_conversation_generation_in_tx(
            &mut *conn,
            owner_id,
            conversation_id,
            &effective_key,
            now,
        )
        .await?
    } else {
        sync_conversation_generation_in_tx(
            &mut *conn,
            owner_id,
            conversation_id,
            &effective_key,
            now,
        )
        .await?
    };
    let mut changed = conversation_changed;
    let mut effective_changed = force_clear || conversation_changed;
    let holds_before = queue.hold_reasons.0.len();
    let pauses_before = queue.pause_reasons.0.len();
    if !conflict || force_clear {
        queue.hold_reasons.0.retain(|hold| {
            match &delivery.identity {
                QuotaIdentity::Outside { .. } => match hold {
                    // Вне подписки остаётся только своя пауза модели, не подписки;
                    // удержание старой метки снимается вместе со сменой метки.
                    HoldReason::QuotaExhausted {
                        account, unmetered, ..
                    } => *unmetered && !relabelled_old(account),
                    HoldReason::WeeklyReserve { .. } => false,
                    _ => true,
                },
                QuotaIdentity::Subscription { pair, .. } => match hold {
                    HoldReason::QuotaExhausted {
                        provider,
                        account,
                        window,
                        unmetered: false,
                        ..
                    } => {
                        quota_hold_matches_pair(provider, account, pair, harness)
                            && window_text_applies_to_model(window, &delivery.model)
                    }
                    HoldReason::QuotaExhausted {
                        unmetered: true, ..
                    } => false,
                    HoldReason::WeeklyReserve {
                        provider, account, ..
                    } => weekly_hold_matches_pair(provider, account, pair),
                    _ => true,
                },
                QuotaIdentity::LegacyUnknown { .. } => match hold {
                    // Старый путь без доказанной модели не освобождается от правила
                    // харнесса: обычные удержания остаются, своя пауза снимается,
                    // а смена метки старой записи снимает её удержание.
                    HoldReason::QuotaExhausted {
                        provider,
                        account,
                        unmetered: false,
                        ..
                    } => !(relabelled_old(account) && Some(provider.as_str()) == harness_provider),
                    HoldReason::QuotaExhausted {
                        unmetered: true, ..
                    } => false,
                    HoldReason::WeeklyReserve {
                        provider, account, ..
                    } => !(relabelled_old(account) && Some(provider.as_str()) == harness_provider),
                    _ => true,
                },
                QuotaIdentity::Conflict { .. } => true,
            }
        });
        let protected = crate::quota_lifecycle::manual_pi_pause_keys_in_tx(
            &mut *conn,
            conversation_id,
            &queue.pause_reasons.0,
        )
        .await?;
        queue.pause_reasons.0.retain(|pause| {
            if crate::quota_lifecycle::is_manual_pi_pause(pause, &protected) {
                return true;
            }
            let PauseReason::LimitReached {
                provider,
                account,
                window,
                unmetered,
                ..
            } = pause
            else {
                return true;
            };
            match &delivery.identity {
                QuotaIdentity::Outside { .. } => *unmetered && !relabelled_old(account),
                QuotaIdentity::Subscription { pair, .. } => {
                    matches!(pause_matches_pair(pause, pair, harness), Some(true))
                        && window.as_deref().is_none_or(|window| {
                            window_text_applies_to_model(window, &delivery.model)
                        })
                }
                QuotaIdentity::LegacyUnknown { .. } => {
                    !*unmetered
                        && !(relabelled_old(account)
                            && provider
                                .as_deref()
                                .is_none_or(|p| Some(p) == harness_provider))
                }
                QuotaIdentity::Conflict { .. } => true,
            }
        });
    }
    if queue.hold_reasons.0.len() != holds_before || queue.pause_reasons.0.len() != pauses_before {
        effective_changed = true;
        changed = true;
    }
    // Пробуждения той же очереди: читаем без ожидания, чтобы занятое задание само
    // перепроверило устаревшую привязку/эпизод при срабатывании.
    let wakes: Vec<(Uuid, Value)> = sqlx::query_as(
        "select id, payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
          order by id for update skip locked",
    )
    .bind(conversation_id)
    .fetch_all(&mut *conn)
    .await?;
    for (job_id, payload) in wakes {
        let account = payload
            .get("account")
            .and_then(Value::as_str)
            .unwrap_or(canterlot_proto::limits::OWNER_ACCOUNT);
        let unmetered = payload
            .get("unmetered")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let relabel_reason = relabelled_old(account);
        let reason_key = wake_reason_key_from_payload(&payload);
        let legacy_preserved =
            legacy_pi_kimi_wake_proven(delivery, &queue.hold_reasons.0, &payload);
        let epoch_check = wake_epoch_matches_current_with_legacy_in_tx(
            &mut *conn,
            owner_id,
            conversation_id,
            job_id,
            &reason_key,
            legacy_preserved,
        )
        .await?;
        let mut cancel: Option<&str> = None;
        let mut stale_hold = false;
        let recheck = wake_recheck_in_tx(&mut *conn, job_id).await?;
        let window_inapplicable = payload
            .get("window")
            .and_then(Value::as_str)
            .is_some_and(|window| !window_text_applies_to_model(window, &delivery.model));
        if force_clear {
            cancel = Some("binding_changed");
            stale_hold = epoch_check != WakeEpochCheck::Stale;
        } else if epoch_check == WakeEpochCheck::Stale {
            cancel = Some("stale_epoch");
        } else if conflict {
            cancel = None;
        } else if window_inapplicable {
            // Окно Fable у Opus/Sonnet больше не ограничивает эту очередь.
            cancel = Some("model_window");
            stale_hold = true;
        } else if let Some(recheck) = recheck {
            // Новые назначенные пробуждения проверяются по свежей привязке и
            // действующему эпизоду; старая метка получает причину смены записи.
            match &delivery.identity {
                QuotaIdentity::Subscription { pair, .. } if recheck.pair == *pair => {
                    match delivery.binding() {
                        Some(binding) if recheck.binding != *binding => {
                            cancel = Some(if relabel_reason {
                                "account_changed"
                            } else {
                                "binding_changed"
                            });
                            stale_hold = true;
                        }
                        Some(binding) => {
                            match validate_wake_recheck_in_tx(&mut *conn, owner_id, job_id, binding)
                                .await?
                            {
                                WakeCheck::Current(_) => {}
                                WakeCheck::Stale { reason, .. } => {
                                    cancel = Some(match reason {
                                        "episode" => "stale_episode",
                                        "config" => "config_changed",
                                        "epoch" => "stale_epoch",
                                        _ if relabel_reason => "account_changed",
                                        _ => "binding_changed",
                                    });
                                    stale_hold = true;
                                }
                                WakeCheck::Missing => {
                                    cancel = Some("binding_changed");
                                    stale_hold = true;
                                }
                            }
                        }
                        None => {
                            cancel = Some("binding_changed");
                            stale_hold = true;
                        }
                    }
                }
                QuotaIdentity::Subscription { .. } | QuotaIdentity::LegacyUnknown { .. } => {
                    // Назначенное пробуждение старой пары не возвращается к жизни
                    // без доказанной текущей привязки; для старого пути без модели
                    // удерживается только собственная пауза/пометка метки.
                    if delivery.legacy_unknown() {
                        if unmetered {
                            cancel = Some("model_metered");
                        } else if relabel_reason {
                            cancel = Some("account_changed");
                        }
                    } else {
                        cancel = Some(if relabel_reason {
                            "account_changed"
                        } else {
                            "binding_changed"
                        });
                        stale_hold = true;
                    }
                }
                QuotaIdentity::Outside { .. } => {
                    if !unmetered {
                        cancel = Some("model_unmetered");
                    }
                }
                QuotaIdentity::Conflict { .. } => {}
            }
        } else {
            match &delivery.identity {
                QuotaIdentity::Outside { .. } => {
                    if !unmetered {
                        cancel = Some("model_unmetered");
                    }
                }
                QuotaIdentity::Subscription { .. } => {
                    if unmetered {
                        cancel = Some("model_metered");
                    } else if relabel_reason {
                        cancel = Some("account_changed");
                    }
                }
                QuotaIdentity::LegacyUnknown { .. } => {
                    if unmetered {
                        cancel = Some("model_metered");
                    } else if relabel_reason {
                        cancel = Some("account_changed");
                    }
                }
                QuotaIdentity::Conflict { .. } => {}
            }
        }
        if let Some(reason) = cancel {
            sqlx::query(
                "update scheduled_jobs
                    set state='cancelled', result=jsonb_build_object('reason',$2::text),
                        updated_at=clock_timestamp()
                  where id=$1 and state='pending'",
            )
            .bind(job_id)
            .bind(reason)
            .execute(&mut *conn)
            .await?;
            changed = true;
            if (stale_hold || force_clear || relabel_reason) && epoch_check != WakeEpochCheck::Stale
            {
                let before = queue.hold_reasons.0.len();
                remove_hold_for_wake_payload(&mut queue.hold_reasons.0, &payload);
                if queue.hold_reasons.0.len() != before {
                    effective_changed = true;
                }
            }
        }
    }
    // Смена привязки меняет и личность собственной причины ожидания: старые
    // подтверждения и эпохи этой пары больше не действуют, соседние удержания
    // и их таймеры не трогаются.
    if force_clear
        && !conflict
        && let Some(pair) = effective_pair.as_ref()
    {
        let mut reason_keys = BTreeSet::new();
        for hold in &queue.hold_reasons.0 {
            match hold {
                HoldReason::QuotaExhausted {
                    provider,
                    account,
                    window,
                    unmetered: false,
                    ..
                } if quota_hold_matches_pair(provider, account, pair, harness) => {
                    reason_keys.insert(quota_key(provider, account, window));
                }
                HoldReason::WeeklyReserve {
                    provider, account, ..
                } if weekly_hold_matches_pair(provider, account, pair) => {
                    reason_keys.insert(weekly_key(provider, account));
                }
                _ => {}
            }
        }
        for reason_key in reason_keys {
            bump_hold_epoch_in_tx(&mut *conn, owner_id, conversation_id, &reason_key, now).await?;
        }
    }
    // Сохранившееся подходящее удержание квоты должно иметь действующий таймер:
    // смена модели внутри той же пары или обновление поколения ключа не снимают
    // само удержание, но старое задание с прежней эпохой уже не имеет права его
    // трогать. Создаём новое задание с текущей эпохой, не перенося old one_shot.
    if !conflict {
        let quota_holds: Vec<(String, String, String, DateTime<Utc>, bool)> = queue
            .hold_reasons
            .0
            .iter()
            .filter_map(|hold| match hold {
                HoldReason::QuotaExhausted {
                    provider,
                    account,
                    window,
                    wake_at,
                    unmetered,
                } => Some((
                    provider.clone(),
                    account.clone(),
                    window.clone(),
                    *wake_at,
                    *unmetered,
                )),
                _ => None,
            })
            .collect();
        for (provider, account, window_text, wake_at, unmetered) in quota_holds {
            let reason_key = quota_key(&provider, &account, &window_text);
            let pending_ids: Vec<Uuid> = sqlx::query_scalar(
                "select id from scheduled_jobs
                  where conversation_id=$1 and kind='wake' and state='pending'
                    and payload->>'hold_key'=$2
                  order by created_at desc, id desc limit 8",
            )
            .bind(conversation_id)
            .bind(&reason_key)
            .fetch_all(&mut *conn)
            .await?;
            let legacy_preserved = pair.is_some_and(|pair| {
                legacy_pi_kimi_hold_matches(
                    harness,
                    pair,
                    provider.as_str(),
                    account.as_str(),
                    window_text.as_str(),
                )
            });
            let mut current_timer = false;
            for job_id in pending_ids {
                let check = wake_epoch_matches_current_with_legacy_in_tx(
                    &mut *conn,
                    owner_id,
                    conversation_id,
                    job_id,
                    &reason_key,
                    legacy_preserved,
                )
                .await?;
                if matches!(check, WakeEpochCheck::Current | WakeEpochCheck::NotRecorded) {
                    current_timer = true;
                    break;
                }
            }
            if current_timer {
                continue;
            }
            let old: Option<(DateTime<Utc>, Value)> = sqlx::query_as(
                "select run_at, payload from scheduled_jobs
                  where conversation_id=$1 and kind='wake'
                    and payload->>'hold_key'=$2
                  order by created_at desc, id desc limit 1",
            )
            .bind(conversation_id)
            .bind(&reason_key)
            .fetch_optional(&mut *conn)
            .await?;
            let run_at = old.as_ref().map(|(at, _)| *at).unwrap_or(wake_at);
            let resets_at = old
                .as_ref()
                .and_then(|(_, payload)| payload.get("resets_at").cloned())
                .unwrap_or(Value::Null);
            let old_has_account = old
                .as_ref()
                .and_then(|(_, payload)| payload.get("account"))
                .is_some_and(Value::is_string);
            let mut payload = json!({
                "provider": provider.clone(),
                "window": window_text.clone(),
                "hold_key": reason_key.clone(),
                "resets_at": resets_at,
            });
            if account != canterlot_proto::limits::OWNER_ACCOUNT || old_has_account {
                payload["account"] = json!(account.clone());
            }
            if unmetered {
                payload["unmetered"] = json!(true);
            }
            let mut context = None;
            if let (Some(window), QuotaIdentity::Subscription { pair, .. }) =
                (window_from_wire(&window_text), &delivery.identity)
                && quota_hold_matches_pair(&provider, &account, pair, &delivery.harness)
                && let Some(binding) = delivery.binding()
            {
                let episode_id: Option<Uuid> = sqlx::query_scalar(
                    "select id from quota_episodes
                      where owner_id=$1 and subscription=$2 and account=$3
                        and kind='quota' and window_kind=$4 and state='active'
                      order by opened_at desc, id desc limit 1",
                )
                .bind(owner_id)
                .bind(&pair.subscription)
                .bind(&pair.account)
                .bind(window.as_str())
                .fetch_optional(&mut *conn)
                .await?;
                if let Some(episode_id) = episode_id
                    && validate_current_episode_in_tx(
                        &mut *conn,
                        owner_id,
                        episode_id,
                        pair,
                        EpisodeKind::Quota,
                        window,
                    )
                    .await
                    .is_ok()
                {
                    context = Some(QuotaEpisodeBinding {
                        pair: (*pair).clone(),
                        binding: binding.clone(),
                        episode_id,
                        episode_kind: EpisodeKind::Quota,
                        window,
                    });
                }
            }
            if let Some(context) = context {
                schedule_quota_wake(
                    conn,
                    owner_id,
                    conversation_id,
                    &reason_key,
                    run_at,
                    &payload,
                    false,
                    &context,
                    now,
                )
                .await?;
            } else {
                schedule_wake(
                    conn,
                    owner_id,
                    conversation_id,
                    &reason_key,
                    run_at,
                    &payload,
                    false,
                    now,
                )
                .await?;
            }
        }
    }
    // Активные разрешения резерва: чужой эпизод, привязка или правило не дают
    // тратить резерв после смены модели/аккаунта. Старый голый срок без истории
    // grants не переносится на другую пару.
    if force_clear || conversation_changed || conflict || !delivery.legacy_unknown() {
        let active_grants: Vec<(Uuid, String, String, Uuid, String, String, String)> =
            sqlx::query_as(
                "select id, subscription, account, binding_machine_id, binding_harness,
                        binding_group_kind, binding_provider_group
                   from quota_reserve_grants
                  where owner_id=$1 and conversation_id=$2 and revoked_at is null
                  order by id",
            )
            .bind(owner_id)
            .bind(conversation_id)
            .fetch_all(&mut *conn)
            .await?;
        let changed_binding_key = if force_clear {
            effective_group.as_ref().and_then(|group| {
                crate::quota_identity::BindingKey::new(machine_id, harness, group.clone()).ok()
            })
        } else {
            None
        };
        let expected_binding = delivery.binding();
        for (
            grant_id,
            subscription,
            account,
            grant_machine,
            grant_harness,
            group_kind,
            group_value,
        ) in active_grants
        {
            let Ok(grant_pair) = QuotaPair::new(subscription, account) else {
                continue;
            };
            let grant_key = crate::quota_identity::ProviderGroup::parse(&group_kind, &group_value)
                .and_then(|group| {
                    crate::quota_identity::BindingKey::new(grant_machine, &grant_harness, group)
                        .ok()
                });
            let keep = if conflict {
                false
            } else if force_clear {
                match changed_binding_key.as_ref() {
                    Some(key) => grant_key.as_ref() != Some(key),
                    None => false,
                }
            } else if conversation_changed || delivery.exempt() {
                false
            } else {
                match (effective_pair.as_ref(), expected_binding) {
                    (Some(pair), Some(binding)) if pair == &grant_pair => {
                        matches!(
                            validate_reserve_grant_in_tx(
                                &mut *conn,
                                owner_id,
                                conversation_id,
                                &grant_pair,
                                binding,
                                now,
                            )
                            .await?,
                            GrantValidation::Active(_)
                        )
                    }
                    _ => false,
                }
            };
            if !keep {
                sqlx::query(
                    "update quota_reserve_grants
                        set revoked_at=$3, revoked_reason='binding'
                      where id=$1 and owner_id=$2 and revoked_at is null",
                )
                .bind(grant_id)
                .bind(owner_id)
                .bind(now)
                .execute(&mut *conn)
                .await?;
                changed = true;
                effective_changed = true;
            }
        }
    }
    if effective_changed {
        let cleared = sqlx::query(
            "update conversations set reserve_override_until=null
              where id=$1 and owner_id=$2 and reserve_override_until is not null",
        )
        .bind(conversation_id)
        .bind(owner_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if cleared > 0 {
            changed = true;
        }
    }
    // Действующий недельный резерв эффективной пары возвращается в очередь, даже
    // если прежняя пара удержания не имела; для старого нативного хода это часть
    // смены привязки, а не побочный эффект любого пересчёта. Kimi недели не получает.
    let weekly_pair = match pair {
        Some(pair) => Some(pair.clone()),
        None if force_clear => effective_pair.clone(),
        None => None,
    };
    if !conflict && let Some(pair) = weekly_pair.as_ref() {
        let weekly = subscription_registry::by_id(&pair.subscription)
            .is_some_and(|subscription| subscription.windows.contains(&Window::Weekly));
        if weekly {
            let (reserve_active, resets_at) = reserve_active_reset_in_tx(&mut *conn, pair).await?;
            let overridden = if reserve_active {
                if let Some(binding) = delivery.binding() {
                    reserve_override_active_in_tx(
                        &mut *conn,
                        owner_id,
                        conversation_id,
                        pair,
                        binding,
                        now,
                    )
                    .await?
                } else {
                    false
                }
            } else {
                false
            };
            let active = (reserve_active && !overridden).then_some(resets_at);
            if let Some(resets_at) = active {
                let desired = HoldReason::WeeklyReserve {
                    provider: pair.subscription.clone(),
                    account: pair.account.clone(),
                    resets_at,
                };
                let existing = queue.hold_reasons.0.iter().position(|hold| {
                    matches!(
                        hold,
                        HoldReason::WeeklyReserve { provider, account, .. }
                            if weekly_hold_matches_pair(provider, account, pair)
                    )
                });
                match existing {
                    Some(index) if queue.hold_reasons.0[index] == desired => {}
                    Some(index) => {
                        queue.hold_reasons.0[index] = desired;
                        bump_hold_epoch_in_tx(
                            &mut *conn,
                            owner_id,
                            conversation_id,
                            &weekly_key(&pair.subscription, &pair.account),
                            now,
                        )
                        .await?;
                        changed = true;
                    }
                    None => {
                        queue.hold_reasons.0.push(desired);
                        bump_hold_epoch_in_tx(
                            &mut *conn,
                            owner_id,
                            conversation_id,
                            &weekly_key(&pair.subscription, &pair.account),
                            now,
                        )
                        .await?;
                        changed = true;
                    }
                }
            } else {
                let before = queue.hold_reasons.0.len();
                queue.hold_reasons.0.retain(|hold| match hold {
                    HoldReason::WeeklyReserve {
                        provider, account, ..
                    } => !weekly_hold_matches_pair(provider, account, pair),
                    _ => true,
                });
                if queue.hold_reasons.0.len() != before {
                    bump_hold_epoch_in_tx(
                        &mut *conn,
                        owner_id,
                        conversation_id,
                        &weekly_key(&pair.subscription, &pair.account),
                        now,
                    )
                    .await?;
                    changed = true;
                }
            }
        }
    }
    Ok(changed)
}

/// Сверка лимитных удержаний с моделью следующей доставки под уже взятой очередью.
/// `true` — очередь изменилась и выдаче нужен толчок.
/// Запомнить текущую эффективную идентичность разговора перед изменением модели:
/// последующий пересчёт сравнит с ней и поднимет поколение только при настоящей смене.
pub(crate) async fn remember_conversation_effective_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id).await?;
    let Some(delivery) = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
        &mut *conn,
        &snapshot,
        conversation_id,
    )
    .await?
    else {
        return Ok(());
    };
    sync_delivery_generation_in_tx(&mut *conn, owner_id, conversation_id, &delivery, now).await?;
    Ok(())
}

async fn load_reconcile_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<QuotaSnapshot, sqlx::Error> {
    let mut reads = Vec::with_capacity(4);
    for _ in 0..4 {
        let read = crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?;
        let stable = read.is_some();
        reads.push(read);
        if stable {
            break;
        }
    }
    finish_snapshot_rereads(reads)
}

#[cfg(feature = "testkit")]
#[derive(Clone)]
pub struct ReconcileGuardGate {
    pub entered: std::sync::Arc<tokio::sync::Notify>,
    pub release: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(feature = "testkit")]
static RECONCILE_GUARD_STALLS: std::sync::Mutex<Vec<(Uuid, ReconcileGuardGate)>> =
    std::sync::Mutex::new(Vec::new());

/// Управляемая остановка перед замком пары/группы под очередью для проверки
/// гонки с уже зафиксированным писателем привязки.
#[cfg(feature = "testkit")]
pub fn arm_reconcile_guard_stall(conversation_id: Uuid) -> ReconcileGuardGate {
    let gate = ReconcileGuardGate {
        entered: std::sync::Arc::new(tokio::sync::Notify::new()),
        release: std::sync::Arc::new(tokio::sync::Notify::new()),
    };
    RECONCILE_GUARD_STALLS
        .lock()
        .expect("reconcile guard stalls")
        .push((conversation_id, gate.clone()));
    gate
}

#[cfg(feature = "testkit")]
async fn stall_before_reconcile_guard(conversation_id: Uuid) {
    let gate = {
        let mut stalls = RECONCILE_GUARD_STALLS
            .lock()
            .expect("reconcile guard stalls");
        stalls
            .iter()
            .position(|(id, _)| *id == conversation_id)
            .map(|index| stalls.remove(index).1)
    };
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
}

#[cfg(not(feature = "testkit"))]
async fn stall_before_reconcile_guard(_conversation_id: Uuid) {}

pub(crate) async fn reconcile_exemption_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    queue: &mut LockedQueue,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let owner: Option<(Uuid, Uuid)> =
        sqlx::query_as("select owner_id, machine_id from conversations where id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((owner_id, machine_id)) = owner else {
        return Ok(false);
    };
    // Писатель привязки мог зафиксироваться между разрешением и взятым общим
    // замком группы: после стражей снимок перепроверяется и разрешение
    // повторяется ограниченное число раз, без ожидания под очередью.
    for _ in 0..4 {
        let snapshot = load_reconcile_snapshot(&mut *conn, owner_id).await?;
        let Some(delivery) = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
            &mut *conn,
            &snapshot,
            conversation_id,
        )
        .await?
        else {
            return Ok(false);
        };
        stall_before_reconcile_guard(conversation_id).await;
        guard_model_fallback_pair_in_tx(&mut *conn, owner_id, machine_id, &delivery).await?;
        let Some(after) =
            crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?
        else {
            continue;
        };
        if after.guard() != snapshot.guard() {
            continue;
        }
        let Some(delivery_now) = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
            &mut *conn,
            &after,
            conversation_id,
        )
        .await?
        else {
            return Ok(false);
        };
        if delivery_signature(&delivery_now) != delivery_signature(&delivery) {
            guard_model_fallback_pair_in_tx(&mut *conn, owner_id, machine_id, &delivery_now)
                .await?;
            continue;
        }
        let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        let changed = reconcile_queue_with_snapshot_in_tx(
            &mut *conn,
            owner_id,
            conversation_id,
            machine_id,
            queue,
            &delivery_now,
            now,
            false,
            &[],
        )
        .await?;
        if !changed {
            return Ok(false);
        }
        clear_resume_in_tx(conn, conversation_id, None, correlation_id).await?;
        let slot = queue.slot()?;
        queue.save(conn, &slot, None, correlation_id).await?;
        release_held_notifications_in_tx(conn, conversation_id, now).await?;
        return Ok(true);
    }
    Err(sqlx::Error::Protocol(MODEL_SNAPSHOT_BUSY.to_owned()))
}

fn resolved_next_from_row(
    snapshot: &QuotaSnapshot,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    current: &str,
    pending: Option<&Value>,
) -> crate::limits_exemption::ResolvedDelivery {
    let model = crate::limits_exemption::next_model(current, pending);
    crate::limits_exemption::resolve_command_from_snapshot(
        snapshot,
        owner_id,
        machine_id,
        harness,
        model,
        pending
            .and_then(|value| value.get("model"))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty()),
    )
}

async fn load_owner_snapshot_guarded(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<QuotaSnapshot, sqlx::Error> {
    for _ in 0..4 {
        if let Some(snapshot) =
            crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?
        {
            return Ok(snapshot);
        }
    }
    Err(sqlx::Error::Protocol(
        "quota snapshot changed while reconciling owner".into(),
    ))
}

async fn owner_queue_pairs_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<Vec<(Uuid, String, String)>, sqlx::Error> {
    sqlx::query_as(
        "select c.id, h->>'provider', coalesce(h->>'account','owner')
           from conversations c
           join queue_state q on q.conversation_id=c.id
           cross join lateral jsonb_array_elements(q.hold_reasons) h
          where c.owner_id=$1 and h->>'reason' in ('quota_exhausted','weekly_reserve')
         union
         select c.id, h->>'provider', coalesce(h->>'account','owner')
           from conversations c
           join queue_state q on q.conversation_id=c.id
           cross join lateral jsonb_array_elements(q.pause_reasons) h
          where c.owner_id=$1 and h->>'reason'='limit_reached'
            and coalesce(h->>'provider','') <> ''
         union
         select j.conversation_id, j.payload->>'provider',
                coalesce(j.payload->>'account','owner')
           from scheduled_jobs j
          where j.owner_id=$1 and j.kind='wake' and j.state='pending'
            and j.conversation_id is not null
            and coalesce(j.payload->>'provider','') <> ''
         union
         select conversation_id, subscription, account
           from quota_reserve_grants
          where owner_id=$1 and revoked_at is null",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await
}

/// Проверенный и уже запертый набор разговоров и пар для записи привязки:
/// пересчёт не расширяет его и не ждёт недостающие строки пар под очередью.
pub(crate) struct CheckedBindingScope {
    pub conversation_ids: BTreeSet<Uuid>,
    pub providers: BTreeSet<(String, String)>,
    pub locked_providers: BTreeSet<(String, String)>,
}

async fn guard_checked_binding_providers_in_tx(
    conn: &mut PgConnection,
    checked: &CheckedBindingScope,
) -> Result<(), sqlx::Error> {
    for (provider, account) in &checked.providers {
        if checked
            .locked_providers
            .contains(&(provider.clone(), account.clone()))
        {
            continue;
        }
        let found = sqlx::query_scalar::<_, String>(
            "select provider from provider_limits
              where provider=$1 and account=$2 for share nowait",
        )
        .bind(provider)
        .bind(account)
        .fetch_optional(&mut *conn)
        .await;
        match found {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(sqlx::Error::Protocol(BINDING_SCOPE_BUSY.to_owned()));
            }
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => {
                return Err(sqlx::Error::Protocol(BINDING_SCOPE_BUSY.to_owned()));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn reconcile_scoped_with_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    machine_id: Option<Uuid>,
    scope_keys: &[crate::quota_identity::BindingKey],
    affected_pairs: &[QuotaPair],
    relabelled: &[RelabelChange],
    changed_key: Option<&crate::quota_identity::BindingKey>,
    all_owner: bool,
    checked: Option<&CheckedBindingScope>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    if !all_owner
        && machine_id.is_none()
        && scope_keys.is_empty()
        && affected_pairs.is_empty()
        && relabelled.is_empty()
        && changed_key.is_none()
    {
        return Ok(Vec::new());
    }
    let snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id).await?;
    let conversations: Vec<(Uuid, Uuid, String, String, Option<Value>)> = sqlx::query_as(
        "select c.id, c.machine_id, c.harness, c.model, c.pending_settings
           from conversations c where c.owner_id=$1 order by c.id",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let deliveries = crate::limits_exemption::resolve_owner_conversations_with_snapshot(
        &mut *conn, owner_id, &snapshot,
    )
    .await?;
    let states: HashMap<Uuid, String> = sqlx::query_as::<_, (Uuid, i64, String)>(
        "select conversation_id, hold_generation, effective_key
           from quota_conversation_state where owner_id=$1",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|(id, _, key)| (id, key))
    .collect();
    let affected_set: BTreeSet<QuotaPair> = affected_pairs.iter().cloned().collect();
    let refs = owner_queue_pairs_in_tx(&mut *conn, owner_id).await?;
    let mut refs_by_conversation: HashMap<Uuid, Vec<(String, String)>> = HashMap::new();
    for (id, provider, account) in &refs {
        refs_by_conversation
            .entry(*id)
            .or_default()
            .push((provider.clone(), account.clone()));
    }
    let binding_only = changed_key.is_some()
        && !all_owner
        && scope_keys.is_empty()
        && affected_pairs.is_empty()
        && relabelled.is_empty();
    let mut candidates = BTreeSet::new();
    for (id, conv_machine, harness, current, pending) in &conversations {
        let delivery = &deliveries[id];
        let signature = delivery_signature(delivery);
        let stored_changed = states
            .get(id)
            .is_some_and(|stored| !stored.is_empty() && stored != &signature);
        let normal_group =
            crate::quota_identity::binding_group_for_model(harness, &delivery.model).ok();
        let binding_group = if changed_key.is_some() {
            delivery_binding_group(delivery)
        } else {
            normal_group.clone()
        };
        let scope_match = scope_keys.iter().any(|key| {
            key.machine_id == *conv_machine
                && key.harness == *harness
                && normal_group.as_ref() == Some(&key.group)
        });
        let key_match = changed_key.is_some_and(|key| {
            key.machine_id == *conv_machine
                && key.harness == *harness
                && binding_group.as_ref() == Some(&key.group)
        });
        let relabel_match = relabelled.iter().any(|change| {
            change
                .machine_id
                .is_none_or(|machine| machine == *conv_machine)
                && change.harness == *harness
                && (change.old_account == delivery.account
                    || change.new_account == delivery.account)
        });
        let pair_match = if changed_key.is_some() {
            delivery_effective_pair(delivery)
        } else {
            delivery.pair().cloned()
        }
        .as_ref()
        .is_some_and(|pair| affected_set.contains(pair));
        let override_match = normal_group.as_ref().is_some_and(|group| {
            crate::quota_identity::BindingKey::new(*conv_machine, harness, group.clone())
                .ok()
                .and_then(|key| snapshot.overrides.get(&key))
                .and_then(|rule| rule.target.pair())
                .is_some_and(|pair| affected_set.contains(pair))
        });
        let reference_match = refs_by_conversation.get(id).is_some_and(|pairs| {
            pairs.iter().any(|(provider, account)| {
                QuotaPair::new(provider.clone(), account.clone())
                    .ok()
                    .is_some_and(|pair| affected_set.contains(&pair))
            })
        });
        let _ = (current, pending);
        if binding_only {
            if key_match {
                candidates.insert(*id);
            }
        } else if all_owner
            || stored_changed
            || scope_match
            || key_match
            || relabel_match
            || pair_match
            || override_match
            || reference_match
        {
            candidates.insert(*id);
        }
    }
    if candidates.is_empty() {
        if let Some(checked) = checked {
            if !checked.conversation_ids.is_empty() {
                return Err(sqlx::Error::Protocol(BINDING_SCOPE_BUSY.to_owned()));
            }
            guard_checked_binding_providers_in_tx(&mut *conn, checked).await?;
        }
        return Ok(Vec::new());
    }
    let mut providers: BTreeSet<(String, String)> = affected_set
        .iter()
        .map(|pair| (pair.subscription.clone(), pair.account.clone()))
        .collect();
    for (id, conv_machine, harness, _, _) in &conversations {
        if !candidates.contains(id) {
            continue;
        }
        if let Some(pair) = delivery_effective_pair(&deliveries[id]) {
            providers.insert((pair.subscription.clone(), pair.account.clone()));
        } else if let Some(provider) = canterlot_proto::harness::provider_of(harness) {
            providers.insert((provider.to_owned(), deliveries[id].account.clone()));
        }
        if let Some(provider) = canterlot_proto::harness::provider_of(harness) {
            let account =
                crate::limits::harness_account(&mut *conn, *conv_machine, harness).await?;
            providers.insert((provider.to_owned(), account));
        }
        if let Some(pairs) = refs_by_conversation.get(id) {
            for (provider, account) in pairs {
                if !provider.is_empty() {
                    providers.insert((provider.clone(), account.clone()));
                }
            }
        }
    }
    if let Some(checked) = checked {
        if candidates != checked.conversation_ids || !providers.is_subset(&checked.providers) {
            return Err(sqlx::Error::Protocol(BINDING_SCOPE_BUSY.to_owned()));
        }
        guard_checked_binding_providers_in_tx(&mut *conn, checked).await?;
    } else {
        for (provider, account) in &providers {
            limits::lock_provider_existing(&mut *conn, provider, account).await?;
        }
    }
    let ids: Vec<Uuid> = candidates.iter().copied().collect();
    let mut queues = lock_queues(&mut *conn, &ids).await?;
    let mut queue_by_id: HashMap<Uuid, LockedQueue> = queues
        .drain(..)
        .map(|queue| (queue.conversation_id, queue))
        .collect();
    let fresh_snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id).await?;
    if fresh_snapshot.guard() != snapshot.guard() {
        return Err(sqlx::Error::Protocol(if checked.is_some() {
            BINDING_SCOPE_BUSY.to_owned()
        } else {
            "quota snapshot changed while reconciling owner".into()
        }));
    }
    let mut fresh_deliveries = crate::limits_exemption::resolve_owner_conversations_with_snapshot(
        &mut *conn,
        owner_id,
        &fresh_snapshot,
    )
    .await?;
    let mut changed_ids = Vec::new();
    for (id, conv_machine, harness, current, pending) in conversations {
        if !candidates.contains(&id) {
            continue;
        }
        let Some(mut queue) = queue_by_id.remove(&id) else {
            continue;
        };
        let delivery = fresh_deliveries.remove(&id).unwrap_or_else(|| {
            resolved_next_from_row(
                &fresh_snapshot,
                owner_id,
                conv_machine,
                &harness,
                &current,
                pending.as_ref(),
            )
        });
        let force_clear = changed_key.is_some_and(|key| {
            key.machine_id == conv_machine
                && key.harness == harness
                && delivery_binding_group(&delivery).as_ref() == Some(&key.group)
        });
        let changed = reconcile_queue_with_snapshot_in_tx(
            &mut *conn,
            owner_id,
            id,
            conv_machine,
            &mut queue,
            &delivery,
            now,
            force_clear,
            relabelled,
        )
        .await?;
        if !changed {
            continue;
        }
        clear_resume_in_tx(&mut *conn, id, None, correlation_id).await?;
        let slot = queue.slot()?;
        queue.save(&mut *conn, &slot, None, correlation_id).await?;
        release_held_notifications_in_tx(&mut *conn, id, now).await?;
        changed_ids.push(id);
    }
    Ok(changed_ids)
}

/// Кандидаты и пары блокировок для смены привязки ключа: тот же набор
/// разговоров и строк пар, что берёт `reconcile_scoped_with_in_tx(changed_key)`.
/// Нужен API источников, чтобы проверить влияние предпросмотра и взять замки в
/// общем порядке до записи правила и без новых ожиданий под очередью.
pub(crate) struct BindingReconcileScope {
    pub conversation_ids: Vec<Uuid>,
    pub providers: Vec<(String, String)>,
}

pub(crate) async fn binding_reconcile_scope_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    snapshot: &QuotaSnapshot,
    key: &crate::quota_identity::BindingKey,
) -> Result<BindingReconcileScope, sqlx::Error> {
    let rows: Vec<(Uuid, Uuid, String, String, Option<Value>)> = sqlx::query_as(
        "select id, machine_id, harness, model, pending_settings
           from conversations where owner_id=$1 and machine_id=$2 and harness=$3
          order by id",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .fetch_all(&mut *conn)
    .await?;
    let harness_provider = canterlot_proto::harness::provider_of(&key.harness);
    let harness_account = match harness_provider {
        Some(_) => {
            Some(crate::limits::harness_account(&mut *conn, key.machine_id, &key.harness).await?)
        }
        None => None,
    };
    let mut conversation_ids = Vec::new();
    let mut providers: BTreeSet<(String, String)> = BTreeSet::new();
    for (id, machine_id, harness, current, pending) in rows {
        let delivery = resolved_next_from_row(
            snapshot,
            owner_id,
            machine_id,
            &harness,
            &current,
            pending.as_ref(),
        );
        let group = delivery_binding_group(&delivery);
        if group.as_ref() != Some(&key.group) {
            continue;
        }
        conversation_ids.push(id);
        if let Some(pair) = delivery_effective_pair(&delivery) {
            providers.insert((pair.subscription.clone(), pair.account.clone()));
        } else if let Some(provider) = harness_provider {
            providers.insert((provider.to_owned(), delivery.account.clone()));
        }
        if let (Some(provider), Some(account)) = (harness_provider, harness_account.as_ref()) {
            providers.insert((provider.to_owned(), account.clone()));
        }
    }
    let id_set: BTreeSet<Uuid> = conversation_ids.iter().copied().collect();
    for (id, provider, account) in owner_queue_pairs_in_tx(&mut *conn, owner_id).await? {
        if id_set.contains(&id) && !provider.is_empty() {
            providers.insert((provider, account));
        }
    }
    // Возможная пара нового или покидающего группу разговора: смена модели берёт
    // строку пары до очереди, поэтому эти строки не дают группе измениться незаметно.
    if harness_provider.is_some() {
        let account = snapshot
            .harness(key.machine_id, &key.harness)
            .filter(|harness| canterlot_proto::limits::valid_account(&harness.account))
            .map(|harness| harness.account.clone())
            .unwrap_or_else(|| canterlot_proto::limits::OWNER_ACCOUNT.to_owned());
        let probe_model = match &key.group {
            crate::quota_identity::ProviderGroup::Native => "synthetic-probe".to_owned(),
            crate::quota_identity::ProviderGroup::Prefix(prefix) => format!("{prefix}/probe"),
        };
        if let crate::quota_identity::AutoSubscription::Subscription(subscription) =
            crate::quota_identity::auto_subscription(&key.harness, &probe_model)
            && let Ok(pair) = QuotaPair::new(subscription, account)
        {
            providers.insert((pair.subscription, pair.account));
        }
        if let Some(pair) = snapshot
            .overrides
            .get(key)
            .and_then(|rule| rule.target.pair())
        {
            providers.insert((pair.subscription.clone(), pair.account.clone()));
        }
    }
    Ok(BindingReconcileScope {
        conversation_ids,
        providers: providers.into_iter().collect(),
    })
}

/// Сверка после отчёта машины без указания машины: совместимый вход прежних
/// вызовов, пересчитывает очереди владельца целиком.
pub async fn reconcile_after_report_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    relabelled: &[(String, String, String)],
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let changes: Vec<RelabelChange> = relabelled
        .iter()
        .map(|(harness, old, new)| RelabelChange {
            machine_id: None,
            harness: harness.clone(),
            old_account: old.clone(),
            new_account: new.clone(),
        })
        .collect();
    reconcile_scoped_with_in_tx(
        conn,
        owner_id,
        now,
        correlation_id,
        None,
        &[],
        &[],
        &changes,
        None,
        true,
        None,
    )
    .await
}

/// Сверка после отчёта конкретной машины: только затронутые ключи этой машины и
/// пары, чья доступность изменилась (включая зависимые ручные цели). Пустой набор
/// изменений не берёт ни строк пар, ни очередей.
#[allow(clippy::too_many_arguments)]
pub async fn reconcile_machine_catalog_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    scope_keys: &[crate::quota_identity::BindingKey],
    affected_pairs: &[QuotaPair],
    relabelled: &[(String, String, String)],
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    if scope_keys.is_empty() && affected_pairs.is_empty() && relabelled.is_empty() {
        return Ok(Vec::new());
    }
    let changes: Vec<RelabelChange> = relabelled
        .iter()
        .map(|(harness, old, new)| RelabelChange {
            machine_id: Some(machine_id),
            harness: harness.clone(),
            old_account: old.clone(),
            new_account: new.clone(),
        })
        .collect();
    reconcile_scoped_with_in_tx(
        conn,
        owner_id,
        now,
        correlation_id,
        Some(machine_id),
        scope_keys,
        affected_pairs,
        &changes,
        None,
        false,
        None,
    )
    .await
}

/// Точка входа будущего API привязки: вызывается в той же транзакции после
/// `set_override_in_tx`/`reset_override_in_tx` (владелец уже под `lock_owner`).
/// Меняется только авторизация разговоров этого ключа; общие эпизоды пары и
/// соседние разговоры на той же паре остаются нетронутыми.
pub async fn reconcile_binding_change_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &crate::quota_identity::BindingKey,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    reconcile_scoped_with_in_tx(
        conn,
        owner_id,
        now,
        correlation_id,
        Some(key.machine_id),
        &[],
        &[],
        &[],
        Some(key),
        false,
        None,
    )
    .await
}

pub(crate) async fn reconcile_binding_change_checked_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &crate::quota_identity::BindingKey,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    checked: &CheckedBindingScope,
) -> Result<Vec<Uuid>, sqlx::Error> {
    reconcile_scoped_with_in_tx(
        conn,
        owner_id,
        now,
        correlation_id,
        Some(key.machine_id),
        &[],
        &[],
        &[],
        Some(key),
        false,
        Some(checked),
    )
    .await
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

pub(crate) async fn lock_queues(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<LockedQueue>, sqlx::Error> {
    sqlx::query_as("select * from queue_state where conversation_id=any($1) order by conversation_id for update")
        .bind(ids).fetch_all(conn).await
}

async fn owner_deliveries_with_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<
    (
        QuotaSnapshot,
        HashMap<Uuid, crate::limits_exemption::ResolvedDelivery>,
    ),
    sqlx::Error,
> {
    let snapshot = {
        let mut found = None;
        for _ in 0..4 {
            if let Some(snapshot) =
                crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?
            {
                found = Some(snapshot);
                break;
            }
        }
        found.ok_or_else(|| {
            sqlx::Error::Protocol("quota snapshot changed while reading owner queues".into())
        })?
    };
    let deliveries = crate::limits_exemption::resolve_owner_conversations_with_snapshot(
        &mut *conn, owner_id, &snapshot,
    )
    .await?;
    Ok((snapshot, deliveries))
}

async fn conversation_on_named_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    pair: &QuotaPair,
) -> Result<bool, sqlx::Error> {
    if pair.subscription != crate::quota_lifecycle::GO_SUBSCRIPTION {
        return Ok(false);
    }
    let named: bool = sqlx::query_scalar(
        "select exists(
           select 1 from go_chat_bindings g
             join conversations c on c.id=g.conversation_id
            where g.conversation_id=$1 and g.owner_id=$2 and g.account=$3
              and c.id=$1 and c.owner_id=$2 and c.harness=g.harness)",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(&pair.account)
    .fetch_one(&mut *conn)
    .await?;
    Ok(named)
}

#[allow(clippy::too_many_arguments)]
async fn leave_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    effect: &mut WeeklyEffect,
) -> Result<(), sqlx::Error> {
    limits::lock_provider(conn, &pair.subscription, &pair.account).await?;
    let (_, resets_at) = reserve_active_reset_in_tx(&mut *conn, pair).await?;
    let episode = ensure_active_episode_in_tx(
        conn,
        owner_id,
        pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        resets_at,
        now,
    )
    .await
    .map_err(|error| match error {
        crate::quota_store::QuotaStoreError::Db(error) => error,
        other => sqlx::Error::Protocol(other.to_string()),
    })?;
    sqlx::query(
        "update provider_limits
            set weekly_reserve_active=false, weekly_reserve_resets_at=null,
                weekly_low_count=0, weekly_low_at=null, updated_at=$3
          where provider=$1 and account=$2",
    )
    .bind(&pair.subscription)
    .bind(&pair.account)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let (snapshot, mut deliveries) = owner_deliveries_with_snapshot(&mut *conn, owner_id).await?;
    let mut ids: BTreeSet<Uuid> = sqlx::query_scalar(
        "select c.id from conversations c join queue_state q on q.conversation_id=c.id
          where c.owner_id=$1
            and exists(select 1 from jsonb_array_elements(q.hold_reasons) h
                        where h->>'reason'='weekly_reserve' and h->>'provider'=$2
                          and coalesce(h->>'account','owner')=$3)
          order by c.id",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let grants: Vec<Uuid> = sqlx::query_scalar(
        "select distinct conversation_id from quota_reserve_grants
          where owner_id=$1 and subscription=$2 and account=$3 and revoked_at is null
          order by conversation_id",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?;
    ids.extend(grants);
    let overrides: Vec<Uuid> = sqlx::query_scalar(
        "select id from conversations
          where owner_id=$1 and reserve_override_until is not null order by id",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    for id in overrides {
        let named = conversation_on_named_pair_in_tx(&mut *conn, owner_id, id, pair).await?;
        if named || deliveries.get(&id).and_then(|delivery| delivery.pair()) == Some(pair) {
            ids.insert(id);
        }
    }
    let ids: Vec<Uuid> = ids.into_iter().collect();
    let queues = lock_queues(&mut *conn, &ids).await?;
    if !crate::quota_snapshot::snapshot_still_current_in_tx(&mut *conn, &snapshot).await? {
        let (_, fresh) = owner_deliveries_with_snapshot(&mut *conn, owner_id).await?;
        deliveries = fresh;
    }
    // Смена модели под очередью не поднимает страж снимка: перечитываем текущие
    // разговоры уже под их замками, чтобы не будить и не трогать ушедшего с пары.
    deliveries.extend(
        crate::limits_exemption::resolve_conversations_in_tx(&mut *conn, owner_id, &ids).await?,
    );
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        crunch_enabled: bool,
        resume_pending: bool,
        reserve_override_until: Option<DateTime<Utc>>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "select id, crunch_enabled, resume_pending, reserve_override_until
           from conversations where id=any($1) order by id for no key update",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let hold_key = weekly_key(&pair.subscription, &pair.account);
    let mut payload = json!({
        "provider": pair.subscription,
        "window": "weekly",
        "hold_key": hold_key,
        "verified": true
    });
    if pair.account != canterlot_proto::limits::OWNER_ACCOUNT {
        payload["account"] = json!(pair.account);
    }
    let mut rows_by_id: HashMap<Uuid, Row> = rows.into_iter().map(|row| (row.id, row)).collect();
    for mut queue in queues {
        let id = queue.conversation_id;
        let Some(row) = rows_by_id.remove(&id) else {
            continue;
        };
        let before = queue.hold_reasons.0.len();
        queue.hold_reasons.0.retain(|hold| match hold {
            HoldReason::WeeklyReserve {
                provider, account, ..
            } => !weekly_hold_matches_pair(provider, account, pair),
            _ => true,
        });
        let had = queue.hold_reasons.0.len() != before;
        if had {
            effect.left.push(id);
        }
        let revoked = sqlx::query(
            "update quota_reserve_grants
                set revoked_at=$3, revoked_reason='reserve_exited'
              where owner_id=$1 and conversation_id=$2 and revoked_at is null
                and subscription=$4 and account=$5",
        )
        .bind(owner_id)
        .bind(id)
        .bind(now)
        .bind(&pair.subscription)
        .bind(&pair.account)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        let named = conversation_on_named_pair_in_tx(&mut *conn, owner_id, id, pair).await?;
        let on_pair = named
            || deliveries.get(&id).is_some_and(|delivery| {
                delivery.pair() == Some(pair) || legacy_pair_matches_delivery(delivery, pair)
            });
        if had || revoked > 0 || on_pair {
            bump_hold_epoch_in_tx(conn, owner_id, id, &hold_key, now).await?;
        }
        if (on_pair || revoked > 0) && row.reserve_override_until.is_some() {
            sqlx::query("update conversations set reserve_override_until=null where id=$1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            append(
                conn,
                id,
                "crunch_changed",
                None,
                json!({
                    "enabled": row.crunch_enabled,
                    "resume_pending": row.resume_pending,
                    "reserve_override_until": null
                }),
                correlation_id,
            )
            .await?;
        }
        let slot = queue.slot()?;
        queue.save(conn, &slot, None, correlation_id).await?;
        if had {
            release_held_notifications_in_tx(conn, id, now).await?;
        }
        if row.crunch_enabled && row.resume_pending && !queue.closed {
            let delivery = deliveries.get(&id);
            if !named
                && let (Some(delivery), Some(binding)) =
                    (delivery, delivery.and_then(|delivery| delivery.binding()))
                && delivery.pair() == Some(pair)
            {
                let context = QuotaEpisodeBinding {
                    pair: QuotaPair {
                        subscription: pair.subscription.clone(),
                        account: pair.account.clone(),
                    },
                    binding: (*binding).clone(),
                    episode_id: episode.id,
                    episode_kind: EpisodeKind::WeeklyReserve,
                    window: Window::Weekly,
                };
                schedule_quota_wake(
                    conn, owner_id, id, &hold_key, now, &payload, false, &context, now,
                )
                .await?;
            } else {
                schedule_wake(conn, owner_id, id, &hold_key, now, &payload, false, now).await?;
            }
            effect.woken.push(id);
        }
    }
    limits::emit_changed(
        conn,
        owner_id,
        &pair.subscription,
        &pair.account,
        Window::Weekly,
        correlation_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_weekly_rule_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    invalidate_overrides: bool,
) -> Result<WeeklyEffect, sqlx::Error> {
    let mut effect = WeeklyEffect::default();
    let Some(subscription) = subscription_registry::by_id(&pair.subscription) else {
        return Ok(effect);
    };
    if !subscription.windows.contains(&Window::Weekly) {
        return Ok(effect);
    }
    limits::lock_provider(conn, &pair.subscription, &pair.account).await?;
    let (active, used, current_resets, reserve_resets, low_count): (
        bool,
        Option<i32>,
        Time,
        Time,
        i16,
    ) = sqlx::query_as("select weekly_reserve_active,weekly_used_permille,weekly_resets_at,weekly_reserve_resets_at,weekly_low_count from provider_limits where provider=$1 and account=$2")
        .bind(&pair.subscription)
        .bind(&pair.account)
        .fetch_one(&mut *conn)
        .await?;
    if !active {
        return Ok(effect);
    }
    let settings = crate::limit_settings::effective(conn, owner_id, config).await?;
    let Some(threshold) = settings.reserve_threshold_permille() else {
        leave_pair_in_tx(conn, owner_id, pair, now, correlation_id, &mut effect).await?;
        return Ok(effect);
    };
    let new_window = matches!(
        (current_resets, reserve_resets),
        (Some(current), Some(entered)) if current > entered + TimeDelta::hours(1)
    );
    if (new_window && used.is_some_and(|u| u < threshold)) || low_count >= 2 {
        leave_pair_in_tx(conn, owner_id, pair, now, correlation_id, &mut effect).await?;
        return Ok(effect);
    }
    let mut resets_at = reserve_resets.or(current_resets);
    if new_window {
        sqlx::query("update provider_limits set weekly_reserve_resets_at=$2,weekly_low_count=0,weekly_low_at=null where provider=$1 and account=$3")
            .bind(&pair.subscription)
            .bind(current_resets)
            .bind(&pair.account)
            .execute(&mut *conn)
            .await?;
        resets_at = current_resets;
    }
    ensure_active_episode_in_tx(
        conn,
        owner_id,
        pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        resets_at,
        now,
    )
    .await
    .map_err(|error| match error {
        crate::quota_store::QuotaStoreError::Db(error) => error,
        other => sqlx::Error::Protocol(other.to_string()),
    })?;
    let (snapshot, mut deliveries) = owner_deliveries_with_snapshot(&mut *conn, owner_id).await?;
    let mut ids: BTreeSet<Uuid> = sqlx::query_scalar(
        "select c.id from conversations c join queue_state q on q.conversation_id=c.id
          where c.owner_id=$1
            and exists(select 1 from jsonb_array_elements(q.hold_reasons) h
                        where h->>'reason'='weekly_reserve' and h->>'provider'=$2
                          and coalesce(h->>'account','owner')=$3)
          order by c.id",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    for (id, delivery) in &deliveries {
        if delivery.pair() == Some(pair) || legacy_pair_matches_delivery(delivery, pair) {
            ids.insert(*id);
        }
    }
    if pair.subscription == crate::quota_lifecycle::GO_SUBSCRIPTION {
        let named_ids: Vec<Uuid> = sqlx::query_scalar(
            "select g.conversation_id
               from go_chat_bindings g
               join conversations c on c.id=g.conversation_id
              where g.owner_id=$1 and c.owner_id=$1 and g.account=$2
              order by g.conversation_id",
        )
        .bind(owner_id)
        .bind(&pair.account)
        .fetch_all(&mut *conn)
        .await?;
        ids.extend(named_ids);
    }
    let ids: Vec<Uuid> = ids.into_iter().collect();
    let mut queues = lock_queues(&mut *conn, &ids).await?;
    if !crate::quota_snapshot::snapshot_still_current_in_tx(&mut *conn, &snapshot).await? {
        let (_, fresh_deliveries) = owner_deliveries_with_snapshot(&mut *conn, owner_id).await?;
        deliveries = fresh_deliveries;
    }
    // Под очередью модель могла смениться без изменения стража снимка: решение о
    // входе в резерв и отзыве выдачи принимается по текущей записи разговора.
    deliveries.extend(
        crate::limits_exemption::resolve_conversations_in_tx(&mut *conn, owner_id, &ids).await?,
    );
    let hold = HoldReason::WeeklyReserve {
        provider: pair.subscription.clone(),
        account: pair.account.clone(),
        resets_at,
    };
    for queue in &mut queues {
        let id = queue.conversation_id;
        let named = conversation_on_named_pair_in_tx(&mut *conn, owner_id, id, pair).await?;
        let delivery = deliveries.get(&id);
        if delivery.is_none() && !named {
            continue;
        }
        let effective = named
            || delivery.is_some_and(|delivery| {
                delivery.pair() == Some(pair) || legacy_pair_matches_delivery(delivery, pair)
            });
        if !effective {
            let before = queue.hold_reasons.0.len();
            queue.hold_reasons.0.retain(|hold| match hold {
                HoldReason::WeeklyReserve {
                    provider, account, ..
                } => !weekly_hold_matches_pair(provider, account, pair),
                _ => true,
            });
            if queue.hold_reasons.0.len() != before {
                bump_hold_epoch_in_tx(
                    &mut *conn,
                    owner_id,
                    id,
                    &weekly_key(&pair.subscription, &pair.account),
                    now,
                )
                .await?;
                let slot = queue.slot()?;
                queue.save(conn, &slot, None, correlation_id).await?;
                release_held_notifications_in_tx(conn, id, now).await?;
                effect.left.push(id);
            }
            continue;
        }
        if queue.closed {
            continue;
        }
        if invalidate_overrides {
            let revoked = sqlx::query(
                "update quota_reserve_grants
                    set revoked_at=$3, revoked_reason='config'
                  where owner_id=$1 and conversation_id=$2 and revoked_at is null",
            )
            .bind(owner_id)
            .bind(id)
            .bind(now)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            let cleared = sqlx::query(
                "update conversations set reserve_override_until=null
                  where id=$1 and reserve_override_until is not null",
            )
            .bind(id)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if revoked > 0 || cleared > 0 {
                effect.left.push(id);
            }
        } else {
            let overridden = if named {
                false
            } else if let Some(delivery) = delivery {
                if let Some(binding) = delivery.binding() {
                    reserve_override_active_in_tx(conn, owner_id, id, pair, binding, now).await?
                } else if let Some((owner, legacy_pair, binding)) =
                    legacy_native_target_in_tx(conn, id, delivery).await?
                {
                    owner == owner_id
                        && legacy_pair == *pair
                        && reserve_override_active_in_tx(conn, owner_id, id, pair, &binding, now)
                            .await?
                } else {
                    false
                }
            } else {
                false
            };
            if overridden {
                continue;
            }
        }
        let existing = queue.hold_reasons.0.iter().position(|hold| match hold {
            HoldReason::WeeklyReserve {
                provider, account, ..
            } => weekly_hold_matches_pair(provider, account, pair),
            _ => false,
        });
        if invalidate_overrides && existing.is_some_and(|index| queue.hold_reasons.0[index] == hold)
        {
            bump_hold_epoch_in_tx(
                &mut *conn,
                owner_id,
                id,
                &weekly_key(&pair.subscription, &pair.account),
                now,
            )
            .await?;
            continue;
        }
        let entered = match existing {
            Some(index) if queue.hold_reasons.0[index] == hold => continue,
            Some(index) => {
                queue.hold_reasons.0[index] = hold.clone();
                false
            }
            None => {
                queue.hold_reasons.0.push(hold.clone());
                true
            }
        };
        bump_hold_epoch_in_tx(
            &mut *conn,
            owner_id,
            id,
            &weekly_key(&pair.subscription, &pair.account),
            now,
        )
        .await?;
        let slot = queue.slot()?;
        if entered {
            effect.entered.push(id);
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
                json!({"provider":pair.subscription,"window":"weekly","reason":"weekly_reserve","wake_at":resets_at.map(wire),"resume_pending":pending}),
                correlation_id,
            )
            .await?;
        }
    }
    let check_at = match resets_at {
        Some(at) => at + delta(config.reset_grace)?,
        None => now + delta(verify_delay(config, 0))?,
    };
    schedule_limit_check(conn, owner_id, &pair.subscription, &pair.account, check_at).await?;
    if new_window {
        limits::emit_changed(
            conn,
            owner_id,
            &pair.subscription,
            &pair.account,
            Window::Weekly,
            correlation_id,
        )
        .await?;
    }
    Ok(effect)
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
    if subscription_registry::by_id(provider).is_some() {
        let pair = QuotaPair::new(provider, account)
            .map_err(|_| sqlx::Error::InvalidArgument("invalid quota pair".into()))?;
        return apply_weekly_rule_pair_in_tx(
            conn,
            owner_id,
            &pair,
            config,
            now,
            correlation_id,
            false,
        )
        .await;
    }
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
    let overridden: Vec<Uuid> = Vec::new();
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
                bump_hold_epoch_in_tx(
                    &mut *conn,
                    owner_id,
                    id,
                    &weekly_key(provider, account),
                    now,
                )
                .await?;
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
        bump_hold_epoch_in_tx(
            &mut *conn,
            owner_id,
            id,
            &weekly_key(provider, account),
            now,
        )
        .await?;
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
async fn owner_reserve_pairs_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<BTreeSet<(String, String)>, sqlx::Error> {
    // Порядок блокировок как у приёма отчётов лимитов: сначала все строки провайдеров
    // в отсортированном порядке, потом события и очереди. Иначе смена порогов и отчёт
    // по разным провайдерам берут строки в разном порядке и ловят взаимоблокировку.
    let advertised: Vec<(String, String)> = sqlx::query_as(
        "select mh.provider, mh.account from machine_harnesses mh
           join machines m on m.id=mh.machine_id
          where m.owner_id=$1 and mh.provider <> ''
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
    let mut providers: BTreeSet<(String, String)> = advertised.into_iter().collect();
    // Сессия в кранче без удержания тоже помнит провайдера и учётную запись через свой харнесс.
    let waiting: Vec<(String, String)> = sqlx::query_as(
        "select distinct c.harness, coalesce(mh.account,'owner') from conversations c
           left join machine_harnesses mh on mh.machine_id=c.machine_id and mh.harness=c.harness
          where c.owner_id=$1",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    providers.extend(waiting.iter().filter_map(|(harness, account)| {
        harness::provider_of(harness).map(|provider| (provider.to_owned(), account.clone()))
    }));
    let (_, deliveries) = owner_deliveries_with_snapshot(&mut *conn, owner_id).await?;
    for delivery in deliveries.values() {
        if let Some(pair) = delivery.pair()
            && subscription_registry::by_id(&pair.subscription)
                .is_some_and(|subscription| subscription.windows.contains(&Window::Weekly))
        {
            providers.insert((pair.subscription.clone(), pair.account.clone()));
        }
    }
    let grant_pairs: Vec<(String, String)> = sqlx::query_as(
        "select distinct subscription, account from quota_reserve_grants
          where owner_id=$1 and revoked_at is null order by subscription, account",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    providers.extend(grant_pairs);
    let weekly_rows: Vec<(String, String)> = sqlx::query_as(
        "select provider, account from provider_limits
          where weekly_used_permille is not null
            and provider in ('claude','codex','opencode')
          order by provider, account",
    )
    .fetch_all(&mut *conn)
    .await?;
    // Чужие и не относящиеся к разговорам владельца строки не трогаем.
    let own_weekly_rows: Vec<(String, String)> = weekly_rows
        .into_iter()
        .filter(|pair| providers.contains(pair))
        .collect();
    providers.extend(own_weekly_rows);
    providers.retain(|(provider, _)| {
        limits::known_provider(provider)
            || subscription_registry::by_id(provider)
                .is_some_and(|subscription| subscription.windows.contains(&Window::Weekly))
    });
    Ok(providers)
}

/// Отсортированно берёт существующие строки пар и per-pair advisory-замок
/// владельца до очереди. Advisory не даёт первому наблюдению отсутствующей
/// пары прочитать старый порог и зафиксироваться после смены настроек.
async fn lock_owner_reserve_existing_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<BTreeSet<(String, String)>, sqlx::Error> {
    loop {
        let mut savepoint = conn.begin().await?; // db::begin: savepoint
        let providers = owner_reserve_pairs_in_tx(&mut savepoint, owner_id).await?;
        let mut locked = BTreeSet::new();
        for (provider, account) in &providers {
            if limits::lock_provider_existing(&mut savepoint, provider, account).await? {
                locked.insert((provider.clone(), account.clone()));
            }
        }
        limits::lock_limit_pair_advisories_in_tx(&mut savepoint, owner_id, &providers).await?;
        let after = owner_reserve_pairs_in_tx(&mut savepoint, owner_id).await?;
        let mut stable = after == providers;
        if stable {
            for (provider, account) in &after {
                let exists: bool = sqlx::query_scalar(
                    "select exists(select 1 from provider_limits where provider=$1 and account=$2)",
                )
                .bind(provider)
                .bind(account)
                .fetch_one(&mut *savepoint)
                .await?;
                if exists && !locked.contains(&(provider.clone(), account.clone())) {
                    stable = false;
                    break;
                }
            }
        }
        if stable {
            savepoint.commit().await?;
            break Ok(locked);
        }
        savepoint.rollback().await?;
    }
}

/// Заранее взять строки пар, которые понадобятся пересчёту резерва после решения
/// владельца, до очереди: иначе решение о резерве ждало бы строку пары под очередью.
pub(crate) async fn prelock_owner_reserve_providers_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<(), sqlx::Error> {
    let _locked = lock_owner_reserve_existing_in_tx(conn, owner_id).await?;
    sqlx::query("select set_config('canterlot.reserve_prelocked','on',true)")
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn reapply_reserve_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let settings = crate::limit_settings::effective(conn, owner_id, config).await?;
    let threshold = settings.reserve_threshold_permille();
    // Предварительный захват до очереди уже взял строки; под очередью новые пары
    // не ждём: занятая пара возвращает маркер повтора до любых изменений. Вне
    // очереди (HTTP) набор берётся целиком заново через точку сохранения.
    let prelocked: bool = sqlx::query_scalar::<_, Option<String>>(
        "select current_setting('canterlot.reserve_prelocked', true)",
    )
    .fetch_one(&mut *conn)
    .await?
    .as_deref()
        == Some("on");
    let locked = if prelocked {
        let providers = owner_reserve_pairs_in_tx(&mut *conn, owner_id).await?;
        for (provider, account) in &providers {
            if !limits::try_lock_limit_pair_advisory_in_tx(&mut *conn, owner_id, provider, account)
                .await?
            {
                return Err(sqlx::Error::Protocol(
                    crate::limit_settings::RESERVE_LOCK_BUSY.to_owned(),
                ));
            }
        }
        let mut locked = BTreeSet::new();
        for (provider, account) in &providers {
            let found: Option<String> = sqlx::query_scalar(
                "select provider from provider_limits
                  where provider=$1 and account=$2 for update skip locked",
            )
            .bind(provider)
            .bind(account)
            .fetch_optional(&mut *conn)
            .await?;
            if found.is_some() {
                locked.insert((provider.clone(), account.clone()));
            } else {
                let exists: bool = sqlx::query_scalar(
                    "select exists(select 1 from provider_limits where provider=$1 and account=$2)",
                )
                .bind(provider)
                .bind(account)
                .fetch_one(&mut *conn)
                .await?;
                if exists {
                    return Err(sqlx::Error::Protocol(
                        crate::limit_settings::RESERVE_LOCK_BUSY.to_owned(),
                    ));
                }
            }
        }
        let after = owner_reserve_pairs_in_tx(&mut *conn, owner_id).await?;
        let mut stable = after == providers;
        if stable {
            for (provider, account) in &after {
                let exists: bool = sqlx::query_scalar(
                    "select exists(select 1 from provider_limits where provider=$1 and account=$2)",
                )
                .bind(provider)
                .bind(account)
                .fetch_one(&mut *conn)
                .await?;
                if exists && !locked.contains(&(provider.clone(), account.clone())) {
                    stable = false;
                    break;
                }
            }
        }
        if !stable {
            return Err(sqlx::Error::Protocol(
                crate::limit_settings::RESERVE_LOCK_BUSY.to_owned(),
            ));
        }
        locked
    } else {
        lock_owner_reserve_existing_in_tx(&mut *conn, owner_id).await?
    };

    for (provider, account) in locked {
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
        let pair = subscription_registry::by_id(&provider)
            .filter(|subscription| subscription.windows.contains(&Window::Weekly))
            .and_then(|_| QuotaPair::new(&provider, &account).ok());
        let Some(threshold) = threshold else {
            // Резерв выключен: снимаем удержания тем же путём, что и обычный выход.
            if active {
                let mut effect = WeeklyEffect::default();
                if let Some(pair) = &pair {
                    leave_pair_in_tx(conn, owner_id, pair, now, correlation_id, &mut effect)
                        .await?;
                } else {
                    let harnesses = harness::harnesses_of(&provider);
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
            }
            continue;
        };
        let exit = threshold - i32::from(config.reserve_exit_hysteresis_permille);
        let used = used.unwrap_or(0);
        if active {
            if used < exit {
                let mut effect = WeeklyEffect::default();
                if let Some(pair) = &pair {
                    leave_pair_in_tx(conn, owner_id, pair, now, correlation_id, &mut effect)
                        .await?;
                } else {
                    let harnesses = harness::harnesses_of(&provider);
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
            }
            // Порог сменился: старые подтверждения выхода относятся к прежнему порогу.
            sqlx::query("update provider_limits set weekly_low_count=0,weekly_low_at=null where provider=$1 and account=$2")
                .bind(&provider)
                .bind(&account)
                .execute(&mut *conn)
                .await?;
            if let Some(pair) = &pair {
                apply_weekly_rule_pair_in_tx(
                    conn,
                    owner_id,
                    pair,
                    config,
                    now,
                    correlation_id,
                    true,
                )
                .await?;
            } else {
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
            if let Some(pair) = &pair {
                apply_weekly_rule_pair_in_tx(
                    conn,
                    owner_id,
                    pair,
                    config,
                    now,
                    correlation_id,
                    true,
                )
                .await?;
            } else {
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
        bump_hold_epoch_in_tx(conn, owner_id, id, &hold_key, now).await?;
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
            schedule_wake(conn, row.owner_id, id, &hold_key, now, &payload, false, now).await?;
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

async fn cancel_stale_wake_in_tx(
    conn: &mut PgConnection,
    id: Uuid,
    queue: &mut LockedQueue,
    job: &ClaimedJob,
    reason: &str,
    correlation_id: Uuid,
) -> Result<JobOutcome, sqlx::Error> {
    let reason_key = wake_reason_key_from_payload(&job.payload);
    let has_epoch = crate::quota_store::wake_epoch_in_tx(&mut *conn, job.id)
        .await?
        .is_some();
    let legacy_preserved = if has_epoch {
        false
    } else {
        legacy_pi_kimi_wake_proven_in_tx(&mut *conn, id, &queue.hold_reasons.0, &job.payload)
            .await?
    };
    let epoch_current = wake_epoch_matches_current_with_legacy_in_tx(
        conn,
        job.owner_id,
        id,
        job.id,
        &reason_key,
        legacy_preserved,
    )
    .await?
        != WakeEpochCheck::Stale;
    if epoch_current {
        let before = queue.hold_reasons.0.len();
        remove_hold_for_wake_payload(&mut queue.hold_reasons.0, &job.payload);
        let removed = queue.hold_reasons.0.len() != before;
        if removed {
            bump_hold_epoch_in_tx(conn, job.owner_id, id, &reason_key, chrono::Utc::now()).await?;
            let still_constrained = !queue.hold_reasons.0.is_empty()
                || queue
                    .pause_reasons
                    .0
                    .iter()
                    .any(|pause| matches!(pause, PauseReason::LimitReached { .. }));
            if !still_constrained {
                clear_resume_in_tx(conn, id, None, correlation_id).await?;
            }
            let slot = queue.slot()?;
            queue.save(conn, &slot, None, correlation_id).await?;
            release_held_notifications_in_tx(conn, id, chrono::Utc::now()).await?;
        }
    }
    Ok(JobOutcome::Cancelled(match reason {
        "episode" => "stale_episode",
        "config" => "stale_config",
        "epoch" | "binding" if !epoch_current => "stale_epoch",
        _ => "stale_binding",
    }))
}

/// Пробуждение «кранча»: подтверждение по лимитам, снятие удержания и, если можно, текст продолжения.
pub async fn handle_wake_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<JobOutcome, sqlx::Error> {
    handle_wake_in_tx_with_named_context(conn, job, config, now, correlation_id, None).await
}

pub(crate) struct WakePair {
    pub(crate) named: bool,
    named_chat: bool,
}

/// Привязка действующего чата появляется при его создании. Проверяем только её
/// наличие, чтобы старое задание без именованного чата не ждало владельца.
/// Режим пары читаем отдельным запросом после блокировки владельца.
pub(crate) async fn prepare_wake_pair_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    provider: &str,
    account: &str,
) -> Result<WakePair, sqlx::Error> {
    let named_chat = if provider == crate::quota_lifecycle::GO_SUBSCRIPTION
        && canterlot_proto::limits::valid_account(account)
        && let Some(id) = job.conversation_id
    {
        crate::go_named::is_named_conversation_in_tx(&mut *conn, id).await?
    } else {
        false
    };
    if named_chat {
        crate::conversations::lock_owner(&mut *conn, job.owner_id).await?;
    }
    let named =
        crate::quota_lifecycle::is_named_pair_in_tx(&mut *conn, job.owner_id, provider, account)
            .await?;
    Ok(WakePair { named, named_chat })
}

/// То же пробуждение с доверенным контекстом именованной пары: без него
/// именованное продолжение не подменяется обычным вводом.
/// Вызывать в READ COMMITTED до блокировок пары, опроса и очереди.
pub async fn handle_wake_in_tx_with_named_context(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    named_context: Option<&crate::go_named::NamedValidationContext>,
) -> Result<JobOutcome, sqlx::Error> {
    let provider = job.payload["provider"].as_str().unwrap_or_default();
    let account = job.payload["account"]
        .as_str()
        .unwrap_or(canterlot_proto::limits::OWNER_ACCOUNT);
    let pair = prepare_wake_pair_in_tx(conn, job, provider, account).await?;
    handle_prepared_wake_in_tx(conn, job, config, now, correlation_id, named_context, pair).await
}

pub(crate) async fn handle_prepared_wake_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    named_context: Option<&crate::go_named::NamedValidationContext>,
    pair: WakePair,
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
    if (!limits::known_provider(provider) && subscription_registry::by_id(provider).is_none())
        || !canterlot_proto::limits::valid_account(account)
    {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    }
    // Порядок блокировок: задание, владелец, пара, состояние опроса, очередь, разговор.
    let named = pair.named;
    if named {
        crate::go_usage::lock_poll_pair_in_tx(&mut *conn, job.owner_id, account).await?;
        crate::go_usage::lock_or_create_poll_state_in_tx(&mut *conn, job.owner_id, account, now)
            .await?;
    } else {
        limits::share_provider(conn, provider, account).await?;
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
    let reason_key = wake_reason_key_from_payload(&job.payload);
    let has_epoch = crate::quota_store::wake_epoch_in_tx(&mut *conn, job.id)
        .await?
        .is_some();
    let legacy_preserved = if has_epoch {
        false
    } else {
        legacy_pi_kimi_wake_proven_in_tx(&mut *conn, id, &queue.hold_reasons.0, &job.payload)
            .await?
    };
    if wake_epoch_matches_current_with_legacy_in_tx(
        &mut *conn,
        job.owner_id,
        id,
        job.id,
        &reason_key,
        legacy_preserved,
    )
    .await?
        == WakeEpochCheck::Stale
    {
        // Устаревшее задание не трогает более новое удержание и намерение разговора.
        return Ok(JobOutcome::Cancelled("stale_epoch"));
    }
    let recheck = wake_recheck_in_tx(&mut *conn, job.id).await?;
    let current_delivery = if !named && (recheck.is_some() || payload.verified) {
        let (_, deliveries) = match owner_deliveries_with_snapshot(&mut *conn, job.owner_id).await {
            Ok(value) => value,
            Err(sqlx::Error::Protocol(_)) => {
                return Ok(JobOutcome::Retry {
                    at: now + TimeDelta::seconds(1),
                    poll: false,
                });
            }
            Err(error) => return Err(error),
        };
        let Some(delivery) = deliveries.get(&id).cloned() else {
            return Ok(JobOutcome::Cancelled("conversation_not_found"));
        };
        if let Some(recheck) = recheck.as_ref() {
            let expected_ok = delivery.pair() == Some(&recheck.pair)
                && delivery.binding() == Some(&recheck.binding);
            if !expected_ok {
                return cancel_stale_wake_in_tx(
                    &mut *conn,
                    id,
                    &mut queue,
                    job,
                    "binding",
                    correlation_id,
                )
                .await;
            }
            let Some(expected_binding) = delivery.binding().cloned() else {
                return cancel_stale_wake_in_tx(
                    &mut *conn,
                    id,
                    &mut queue,
                    job,
                    "binding",
                    correlation_id,
                )
                .await;
            };
            match validate_wake_recheck_in_tx(&mut *conn, job.owner_id, job.id, &expected_binding)
                .await?
            {
                WakeCheck::Current(_) => {}
                WakeCheck::Stale { reason, .. } => {
                    return cancel_stale_wake_in_tx(
                        &mut *conn,
                        id,
                        &mut queue,
                        job,
                        reason,
                        correlation_id,
                    )
                    .await;
                }
                WakeCheck::Missing => {
                    return cancel_stale_wake_in_tx(
                        &mut *conn,
                        id,
                        &mut queue,
                        job,
                        "binding",
                        correlation_id,
                    )
                    .await;
                }
            }
        } else {
            // Старое проверенное недельное задание без строки перепроверки всё равно
            // обязано совпасть с текущей парой и доказанной привязкой.
            let expected_pair = QuotaPair {
                subscription: provider.to_owned(),
                account: account.to_owned(),
            };
            let pair_ok = delivery.pair() == Some(&expected_pair)
                || legacy_pair_matches_delivery(&delivery, &expected_pair);
            if !pair_ok {
                return cancel_stale_wake_in_tx(
                    &mut *conn,
                    id,
                    &mut queue,
                    job,
                    "binding",
                    correlation_id,
                )
                .await;
            }
        }
        Some(delivery)
    } else {
        None
    };
    let mut by_clock = false;
    let mut episode_wake_at = None;
    if !payload.verified {
        let hold = queue.hold_reasons.0.iter().find_map(|hold| match hold {
            HoldReason::QuotaExhausted {
                provider: p,
                account: a,
                window: w,
                wake_at,
                unmetered,
            } if p == provider && a == account && w == window.as_str() => {
                Some((*wake_at, *unmetered))
            }
            _ => None,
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
        let still_exempt = if let Some(delivery) = &current_delivery {
            delivery.exempt()
        } else {
            crate::limits_exemption::next_delivery_in_tx(conn, id)
                .await?
                .is_some_and(|delivery| delivery.exempt)
        };
        if unmetered && still_exempt {
            by_clock = true;
        } else {
            let check = if named {
                match crate::quota_lifecycle::check_named_go_reset_in_tx(
                    &mut *conn,
                    job.owner_id,
                    provider,
                    account,
                    window,
                    wake_at,
                    now,
                )
                .await?
                {
                    crate::quota_lifecycle::NamedResetCheck::Verified => ResetCheck::Verified,
                    crate::quota_lifecycle::NamedResetCheck::NotReset => ResetCheck::NotReset,
                    crate::quota_lifecycle::NamedResetCheck::NoReading
                    | crate::quota_lifecycle::NamedResetCheck::Manual => ResetCheck::NoReading,
                }
            } else {
                let readings_provider =
                    readings_provider_in_tx(conn, id, provider, account).await?;
                let resolved_provider = readings_provider.unwrap_or(provider);
                check_reset_confirmed(conn, resolved_provider, account, window, wake_at).await?
            };
            match check {
                ResetCheck::Verified => {}
                ResetCheck::NoReading
                    if !named && now >= wake_at + delta(config.unverified_wake_after)? =>
                {
                    by_clock = true;
                    tracing::warn!(
                        kind = "crunch_wake_unverified",
                        provider,
                        window = window.as_str(),
                        "crunch hold released by the clock without a fresh reading"
                    );
                }
                ResetCheck::NotReset | ResetCheck::NoReading => {
                    if named {
                        crate::go_usage::request_poll_with_interval_in_tx(
                            &mut *conn,
                            job.owner_id,
                            account,
                            crate::go_usage::configured_floor(config),
                            now,
                        )
                        .await?;
                    }
                    return Ok(JobOutcome::Retry {
                        at: now + delta(verify_delay(config, job.attempts))?,
                        poll: !named,
                    });
                }
            }
        }
    }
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
    let protected =
        crate::quota_lifecycle::manual_pi_pause_keys_in_tx(conn, id, &queue.pause_reasons.0)
            .await?;
    // Старое пробуждение может снять своё подтверждённое удержание, но ручная
    // пауза запрещает ему создавать ввод или новое намерение продолжить.
    let manual_pi_refusal =
        crate::quota_lifecycle::has_legacy_manual_pi_pause(&queue.pause_reasons.0, &protected);
    let resume_allowed = crunch || payload.one_shot;
    let named_conversation = named && pair.named_chat;
    let mut deferred_hold = false;
    if payload.verified {
        // Пробуждение после сброса недели создано правилом, уже снявшим удержание `weekly_reserve`.
        if manual_pi_refusal {
            return Ok(JobOutcome::Cancelled("manual_pi_refusal"));
        }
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
        if named_conversation {
            // Снятие удержания именованной пары откладывается до успешной проверки
            // продолжения: отказ контекста или прав не должен оставлять чат без удержания.
            deferred_hold = true;
        } else {
            queue.hold_reasons.0.remove(i);
            bump_hold_epoch_in_tx(&mut *conn, job.owner_id, id, &reason_key, now).await?;
        }
    }
    let live = matches!(
        executions::live(conn, id).await?,
        Some((
            _,
            _,
            ExecutionState::Created | ExecutionState::Starting | ExecutionState::Running
        ))
    );
    let (resume_queued, owner_queued): (bool, bool) = sqlx::query_as("select exists(select 1 from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine') and (state<>'queued' or quota_wake_revoked_at is null) and idempotency_key like 'wake:%'), exists(select 1 from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine') and idempotency_key not like 'wake:%')")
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
    } else if manual_pi_refusal {
        Some("manual_pi_refusal")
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
    if matches!(
        skipped,
        Some("closed" | "crunch_disabled" | "paused" | "manual_pi_refusal")
    ) {
        resume_pending = false;
    }
    let text = resume_text
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| config.default_resume_text.clone());
    let resets_at = payload.resets_at.or(episode_wake_at);
    let slot = queue.slot()?;
    let mut input_id = None;
    let mut named_submitted = false;
    let mut queue_saved = false;
    if skipped.is_none() && named_conversation {
        let Some(context) = named_context else {
            return Ok(JobOutcome::Retry {
                at: now + delta(verify_delay(config, job.attempts))?,
                poll: false,
            });
        };
        let (choice, continuation_turn) =
            match crate::go_named::continuation_choice_in_tx(&mut *conn, job.owner_id, id, context)
                .await
            {
                Ok(choice) => choice,
                Err(crate::go_named::NamedError::Db(error)) => return Err(error),
                Err(_) => {
                    return Ok(JobOutcome::Retry {
                        at: now + delta(verify_delay(config, job.attempts))?,
                        poll: false,
                    });
                }
            };
        let continuation_context = context.clone().with_turn(continuation_turn);
        // Снятие удержания и выдача ввода идут под точкой сохранения: проверка
        // квоты обязана видеть уже снятое подтверждённое удержание, а отказ прав
        // или цены возвращает его и оставляет намерение ждать следующей попытки.
        sqlx::query("savepoint named_wake_continue")
            .execute(&mut *conn)
            .await?;
        if deferred_hold
            && let Some(i) = queue
                .hold_reasons
                .0
                .iter()
                .position(|h| is_quota(h, provider, account, window.as_str()))
        {
            queue.hold_reasons.0.remove(i);
            bump_hold_epoch_in_tx(&mut *conn, job.owner_id, id, &reason_key, now).await?;
        }
        queue.save(conn, &slot, None, correlation_id).await?;
        queue_saved = true;
        let request = SubmitInput {
            owner_id: job.owner_id,
            conversation_id: id,
            idempotency_key: format!("wake:{}", job.id),
            content: vec![ContentBlock::Text { text: text.clone() }],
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
        let submitted = match crate::go_named::submit_input_in_tx(
            &mut *conn,
            &request,
            &choice,
            now,
            &continuation_context,
        )
        .await
        {
            Ok(submitted) => {
                let pair = crate::quota_identity::QuotaPair::new(
                    crate::quota_lifecycle::GO_SUBSCRIPTION,
                    &choice.account,
                )
                .map_err(|_| sqlx::Error::Protocol("invalid named wake pair".into()))?;
                let registration = crate::quota_turns::TurnRegistration {
                    turn_id: submitted.command_id,
                    owner_id: job.owner_id,
                    conversation_id: id,
                    harness: choice.harness.clone(),
                    pair,
                    billing: match choice.pricing {
                        crate::go_named::GoPricing::Paid => crate::quota_turns::TurnBilling::Paid,
                        crate::go_named::GoPricing::Free => crate::quota_turns::TurnBilling::Free,
                    },
                };
                match crate::quota_turns::register_turn_assignment_in_tx(
                    &mut *conn,
                    &registration,
                    now,
                )
                .await
                {
                    Ok(crate::quota_turns::TurnRegistrationOutcome::Created(_))
                    | Ok(crate::quota_turns::TurnRegistrationOutcome::Replayed(_)) => {}
                    Err(crate::quota_turns::TurnAssignmentError::Db(error)) => {
                        return Err(error);
                    }
                    Err(_) => {
                        sqlx::query("rollback to savepoint named_wake_continue")
                            .execute(&mut *conn)
                            .await?;
                        sqlx::query("release savepoint named_wake_continue")
                            .execute(&mut *conn)
                            .await?;
                        return Ok(JobOutcome::Retry {
                            at: now + delta(verify_delay(config, job.attempts))?,
                            poll: false,
                        });
                    }
                }
                submitted
            }
            Err(crate::go_named::NamedError::Db(error)) => return Err(error),
            Err(crate::go_named::NamedError::Submit(SubmitError::Db(error))) => {
                return Err(error);
            }
            Err(crate::go_named::NamedError::Submit(SubmitError::KeyRaceLost)) => {
                return Err(sqlx::Error::Protocol(
                    "named wake submit lost key race".into(),
                ));
            }
            Err(_) => {
                sqlx::query("rollback to savepoint named_wake_continue")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("release savepoint named_wake_continue")
                    .execute(&mut *conn)
                    .await?;
                return Ok(JobOutcome::Retry {
                    at: now + delta(verify_delay(config, job.attempts))?,
                    poll: false,
                });
            }
        };
        sqlx::query("release savepoint named_wake_continue")
            .execute(&mut *conn)
            .await?;
        resume_pending = false;
        sqlx::query("update conversations set resume_pending=false,resume_intent_generation=resume_intent_generation+case when resume_pending then 1 else 0 end where id=$1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
        input_id = Some(submitted.input_id);
        named_submitted = true;
    } else if deferred_hold
        && let Some(i) = queue
            .hold_reasons
            .0
            .iter()
            .position(|h| is_quota(h, provider, account, window.as_str()))
    {
        queue.hold_reasons.0.remove(i);
        bump_hold_epoch_in_tx(&mut *conn, job.owner_id, id, &reason_key, now).await?;
    }
    if !queue_saved {
        queue.save(conn, &slot, None, correlation_id).await?;
    }
    // Удержание снято здесь; доставка сама перепроверит оставшиеся удержания.
    release_held_notifications_in_tx(conn, id, now).await?;
    if skipped.is_none() && !named_submitted {
        resume_pending = false;
        sqlx::query("update conversations set resume_pending=false,resume_intent_generation=resume_intent_generation+case when resume_pending then 1 else 0 end where id=$1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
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
    } else if skipped.is_some() {
        sqlx::query(
            "update conversations set resume_pending=$2,resume_intent_generation=resume_intent_generation+case when resume_pending and not $2 then 1 else 0 end where id=$1 and resume_pending<>$2",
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
    let named =
        crate::quota_lifecycle::is_named_pair_in_tx(&mut *conn, job.owner_id, provider, account)
            .await?;
    if named {
        crate::go_usage::lock_poll_pair_in_tx(&mut *conn, job.owner_id, account).await?;
        crate::go_usage::lock_or_create_poll_state_in_tx(&mut *conn, job.owner_id, account, now)
            .await?;
    } else {
        limits::lock_provider(conn, provider, account).await?;
    }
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
        if subscription_registry::by_id(provider).is_some() {
            let pair = QuotaPair::new(provider, account)
                .map_err(|_| sqlx::Error::InvalidArgument("invalid quota pair".into()))?;
            leave_pair_in_tx(conn, job.owner_id, &pair, now, correlation_id, &mut effect).await?;
        } else {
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
        }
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
    if named {
        crate::go_usage::request_poll_with_interval_in_tx(
            &mut *conn,
            job.owner_id,
            account,
            crate::go_usage::configured_floor(config),
            now,
        )
        .await?;
    }
    Ok(JobOutcome::Retry {
        at: now + delta(wait)?,
        poll: !named,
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
    sqlx::query("update conversations set resume_pending=false,resume_intent_generation=resume_intent_generation+case when resume_pending then 1 else 0 end where id=$1")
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

#[derive(Serialize)]
struct SpendReserveRequest<'a> {
    conversation_id: Uuid,
    proof_conversation_id: Uuid,
    subscription: &'a str,
    account: &'a str,
    episode_id: Uuid,
    conversation_generation: i64,
    hold_generation: i64,
    effective_model: &'a str,
}

/// Ручное продолжение одной сессии за счёт резерва по предъявленному доказательству
/// показанного удержания. Голый срок или запрос без доказательства не принимается.
#[allow(clippy::too_many_arguments)]
pub async fn spend_reserve(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    key: &str,
    expected: &ReserveHoldProof,
    now: DateTime<Utc>,
    dispatcher: &Dispatcher,
    correlation_id: Uuid,
) -> Result<SpendOutcome, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(conversation_id)
            .bind(owner_id)
            .fetch_optional(pool)
            .await?;
    if found.is_none() {
        return Err(CrunchError::NotFound);
    }
    let request = SpendReserveRequest {
        conversation_id,
        proof_conversation_id: expected.conversation_id,
        subscription: &expected.subscription,
        account: &expected.account,
        episode_id: expected.episode_id,
        conversation_generation: expected.conversation_generation,
        hold_generation: expected.hold_generation,
        effective_model: &expected.effective_model,
    };
    let expected = expected.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "spend_reserve",
        &request,
        Some(conversation_id),
        move |conn| {
            let expected = expected.clone();
            Box::pin(async move {
                spend_in_tx(
                    conn,
                    owner_id,
                    conversation_id,
                    None,
                    Some(&expected),
                    now,
                    correlation_id,
                )
                .await
            })
        },
    )
    .await?;
    if outcome.value == SpendOutcome::Continued {
        dispatcher.trigger(conversation_id);
    }
    Ok(outcome.value)
}

/// Идентичность показанного владельцу удержания резерва для действия фазы C:
/// общий эпизод окна дополнен поколениями разговора и конкретной причины ожидания.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReserveHoldProof {
    pub conversation_id: Uuid,
    pub subscription: String,
    pub account: String,
    pub episode_id: Uuid,
    pub conversation_generation: i64,
    pub hold_generation: i64,
    pub effective_model: String,
    /// Информационно для карточки; подтверждение той же модели не меняет доказательство.
    pub pending: bool,
}

/// Состояние действия резерва для разговора.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReserveHoldState {
    Ready,
    PrepareRequired,
    NotHeld,
}

/// Данные для показа владельцу перед подтверждением резерва: что именно тратится
/// и какой остаток и срок сброса известны сейчас.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ReserveHoldDetails {
    pub subscription: String,
    pub subscription_label: String,
    pub account: String,
    pub effective_model: String,
    pub pending: bool,
    pub reserve_remaining_pct: u16,
    pub reserve_used_pct: u16,
    pub weekly_remaining_pct: Option<f64>,
    pub weekly_used_permille: Option<u16>,
    pub weekly_resets_at: Option<String>,
    pub weekly_observed_at: Option<String>,
}

/// Ответ чтения и явной подготовки резерва; GET не пишет и не заводит эпизод.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ReserveHoldView {
    pub conversation_id: Uuid,
    pub state: ReserveHoldState,
    pub proof: Option<ReserveHoldProof>,
    pub details: Option<ReserveHoldDetails>,
}

type ReserveLimitRow = (
    Option<i32>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    bool,
    Option<DateTime<Utc>>,
);

async fn reserve_hold_details_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    config: &LimitsConfig,
    pair: &QuotaPair,
    delivery: &crate::limits_exemption::ResolvedDelivery,
) -> Result<ReserveHoldDetails, sqlx::Error> {
    let settings = crate::limit_settings::effective(&mut *conn, owner_id, config).await?;
    let row: Option<ReserveLimitRow> = sqlx::query_as(
        "select weekly_used_permille, weekly_resets_at, weekly_observed_at,
                weekly_reserve_active, weekly_reserve_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let (used, resets_at, observed_at) = match row {
        Some((used, current, observed, active, reserve)) => {
            let reset = if active {
                let new_window = matches!(
                    (current, reserve),
                    (Some(current), Some(stored)) if current > stored + TimeDelta::hours(1)
                );
                if new_window {
                    current.or(reserve)
                } else {
                    reserve.or(current)
                }
            } else {
                current
            };
            (used, reset, observed)
        }
        None => (None, None, None),
    };
    let subscription = subscription_registry::by_id(&pair.subscription);
    Ok(ReserveHoldDetails {
        subscription: pair.subscription.clone(),
        subscription_label: subscription
            .map(|item| item.label.to_owned())
            .unwrap_or_else(|| pair.subscription.clone()),
        account: pair.account.clone(),
        effective_model: delivery.model.clone(),
        pending: delivery.pending,
        reserve_remaining_pct: settings.reserve_remaining_pct,
        reserve_used_pct: settings.reserve_used_pct(),
        weekly_remaining_pct: used.map(|used| {
            let remaining_permille = 1000 - used.clamp(0, 1000);
            f64::from(remaining_permille) / 10.0
        }),
        weekly_used_permille: used.map(|used| used.clamp(0, 1000) as u16),
        weekly_resets_at: resets_at.map(crate::conversations::time),
        weekly_observed_at: observed_at.map(crate::conversations::time),
    })
}

type QueueReasonsRow = (Json<Vec<HoldReason>>, Json<Vec<PauseReason>>);

// Ручной отказ относится ко всему разговору, даже если его текущая пара
// отличается от провайдера паузы. Само имя Pi без маркера этого не доказывает.
async fn manual_pause_blocks_reserve_in_tx(
    conn: &mut PgConnection,
    id: Uuid,
    pauses: &[PauseReason],
) -> Result<bool, sqlx::Error> {
    let keys = crate::quota_lifecycle::manual_pi_pause_keys_in_tx(conn, id, pauses).await?;
    Ok(crate::quota_lifecycle::has_legacy_manual_pi_pause(
        pauses, &keys,
    ))
}

fn queue_has_active_full_quota(
    holds: &[HoldReason],
    pauses: &[PauseReason],
    pair: &QuotaPair,
    harness: &str,
    windows: &[Window],
    model: &str,
    now: DateTime<Utc>,
) -> bool {
    let now = now.timestamp_micros();
    // Удержание остаётся в очереди до проверки сброса или штатного снятия; срок
    // повтора (`wake_at`) сам по себе не доказывает, что причина исчезла.
    let active_hold = holds.iter().any(|hold| match hold {
        HoldReason::QuotaExhausted {
            provider,
            account,
            window,
            unmetered,
            ..
        } => {
            !*unmetered
                && quota_hold_matches_pair(provider, account, pair, harness)
                && window_from_wire(window).is_none_or(|window| {
                    windows.contains(&window) && window_applies_to_model(window, model)
                })
        }
        _ => false,
    });
    if active_hold {
        return true;
    }
    pauses.iter().any(|pause| match pause {
        PauseReason::LimitReached {
            provider: Some(provider),
            account,
            window,
            resets_at,
            unmetered: false,
            model: None,
        } => {
            quota_hold_matches_pair(provider, account, pair, harness)
                && resets_at.is_none_or(|at| at.timestamp_micros() > now)
                && window
                    .as_deref()
                    .and_then(window_from_wire)
                    .is_none_or(|window| {
                        windows.contains(&window) && window_applies_to_model(window, model)
                    })
        }
        _ => false,
    })
}

fn spend_cutoff(requested: DateTime<Utc>, observed: DateTime<Utc>) -> DateTime<Utc> {
    if observed > requested {
        observed
    } else {
        requested
    }
}

fn reserve_window_expired(reset: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    reset.is_some_and(|at| at.timestamp_micros() <= now.timestamp_micros())
}

async fn fresh_now_in_tx(
    conn: &mut PgConnection,
    requested: DateTime<Utc>,
) -> Result<DateTime<Utc>, sqlx::Error> {
    let db_now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    Ok(spend_cutoff(requested, db_now))
}

/// Прочитать текущее удержание резерва и данные подтверждения без записи.
pub async fn reserve_hold_view_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    config: &LimitsConfig,
    now: DateTime<Utc>,
) -> Result<ReserveHoldView, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(conversation_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if found.is_none() {
        return Err(CrunchError::NotFound);
    }
    let not_held = || ReserveHoldView {
        conversation_id,
        state: ReserveHoldState::NotHeld,
        proof: None,
        details: None,
    };
    let snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id)
        .await
        .map_err(CrunchError::Db)?;
    let Some(delivery) = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
        &mut *conn,
        &snapshot,
        conversation_id,
    )
    .await?
    else {
        return Ok(not_held());
    };
    let Some((pair, _)) = spend_target_for_delivery_in_tx(
        &mut *conn,
        owner_id,
        conversation_id,
        &snapshot,
        &delivery,
    )
    .await?
    else {
        return Ok(not_held());
    };
    let Some(subscription) = subscription_registry::by_id(&pair.subscription) else {
        return Ok(not_held());
    };
    if !subscription.windows.contains(&Window::Weekly) {
        return Ok(not_held());
    }
    let queue: Option<QueueReasonsRow> = sqlx::query_as(
        "select hold_reasons, pause_reasons from queue_state where conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((holds, pauses)) = queue else {
        return Ok(not_held());
    };
    if !holds
        .0
        .iter()
        .any(|hold| is_weekly(hold, &pair.subscription, &pair.account))
    {
        return Ok(not_held());
    }
    let (reserve_active, authoritative_resets) =
        reserve_active_reset_in_tx(&mut *conn, &pair).await?;
    if !reserve_active
        || authoritative_resets.is_some_and(|at| at.timestamp_micros() <= now.timestamp_micros())
    {
        return Ok(not_held());
    }
    if pair_full_quota_in_tx(
        &mut *conn,
        &pair,
        subscription.windows,
        &delivery.model,
        now,
    )
    .await?
        || manual_pause_blocks_reserve_in_tx(conn, conversation_id, &pauses.0).await?
        || queue_has_active_full_quota(
            &holds.0,
            &pauses.0,
            &pair,
            &delivery.harness,
            subscription.windows,
            &delivery.model,
            now,
        )
    {
        return Ok(not_held());
    }
    let details =
        Some(reserve_hold_details_in_tx(&mut *conn, owner_id, config, &pair, &delivery).await?);
    let episode: Option<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id, resets_at from quota_episodes
          where owner_id=$1 and subscription=$2 and account=$3
            and kind='weekly_reserve' and window_kind='weekly' and state='active'
          order by opened_at desc, id desc limit 1",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((episode_id, episode_resets)) = episode else {
        return Ok(ReserveHoldView {
            conversation_id,
            state: ReserveHoldState::PrepareRequired,
            proof: None,
            details,
        });
    };
    let reset_matches = match (authoritative_resets, episode_resets) {
        (Some(left), Some(right)) => left.timestamp_micros() == right.timestamp_micros(),
        (None, None) => true,
        _ => false,
    };
    let spendable = crate::quota_store::validate_spendable_episode_in_tx(
        &mut *conn,
        owner_id,
        episode_id,
        &pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        now,
    )
    .await;
    match spendable {
        Ok(episode) if reset_matches => {
            let (conversation_generation, hold_generation) =
                crate::quota_store::current_hold_generation_in_tx(
                    &mut *conn,
                    owner_id,
                    conversation_id,
                    &weekly_key(&pair.subscription, &pair.account),
                )
                .await?;
            Ok(ReserveHoldView {
                conversation_id,
                state: ReserveHoldState::Ready,
                proof: Some(ReserveHoldProof {
                    conversation_id,
                    subscription: pair.subscription,
                    account: pair.account,
                    episode_id: episode.id,
                    conversation_generation,
                    hold_generation,
                    effective_model: delivery.model,
                    pending: delivery.pending,
                }),
                details,
            })
        }
        Err(crate::quota_store::QuotaStoreError::Db(error)) => Err(CrunchError::Db(error)),
        Ok(_) => Ok(ReserveHoldView {
            conversation_id,
            state: ReserveHoldState::PrepareRequired,
            proof: None,
            details,
        }),
        Err(_) => {
            if episode_resets.is_some_and(|at| at.timestamp_micros() <= now.timestamp_micros())
                && authoritative_resets
                    .is_none_or(|at| at.timestamp_micros() <= now.timestamp_micros())
            {
                Ok(not_held())
            } else {
                Ok(ReserveHoldView {
                    conversation_id,
                    state: ReserveHoldState::PrepareRequired,
                    proof: None,
                    details,
                })
            }
        }
    }
}

/// Согласованное чтение без блокировок и записи.
pub async fn reserve_hold_view(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    config: &LimitsConfig,
    now: DateTime<Utc>,
) -> Result<ReserveHoldView, CrunchError> {
    let mut tx =
        crate::db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let view = reserve_hold_view_in_tx(&mut tx, owner_id, conversation_id, config, now).await?;
    tx.commit().await?;
    Ok(view)
}

/// Явная подготовка старого активного удержания без расхода: идемпотентный
/// аутентифицированный POST не выдаёт разрешение и не запускает ход.
pub async fn prepare_reserve(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    key: &str,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    _correlation_id: Uuid,
) -> Result<ReserveHoldView, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(conversation_id)
            .bind(owner_id)
            .fetch_optional(pool)
            .await?;
    if found.is_none() {
        return Err(CrunchError::NotFound);
    }
    let request = json!({"conversation_id": conversation_id});
    let config = config.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "prepare_reserve",
        &request,
        Some(conversation_id),
        move |conn| {
            let config = config.clone();
            Box::pin(async move {
                let prepared =
                    initialize_reserve_episode_in_tx(conn, owner_id, conversation_id, now).await?;
                if prepared.is_none() {
                    return Err(CrunchError::InvalidState);
                }
                // Итоговый Ready строится по фактическим часам после замков, а не
                // по времени начала запроса.
                let view_now = fresh_now_in_tx(conn, now).await?;
                let view =
                    reserve_hold_view_in_tx(conn, owner_id, conversation_id, &config, view_now)
                        .await?;
                if view.state != ReserveHoldState::Ready {
                    return Err(CrunchError::InvalidState);
                }
                Ok(view)
            })
        },
    )
    .await?;
    Ok(outcome.value)
}

/// Прочитать текущую идентичность резерва для разговора без записи и блокировок.
/// `None`, когда недельное удержание резерва этой пары сейчас не показано.
pub async fn reserve_hold_proof_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<Option<ReserveHoldProof>, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(conversation_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if found.is_none() {
        return Err(CrunchError::NotFound);
    }
    let snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id)
        .await
        .map_err(CrunchError::Db)?;
    let Some(delivery) = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
        &mut *conn,
        &snapshot,
        conversation_id,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some((pair, _)) = spend_target_for_delivery_in_tx(
        &mut *conn,
        owner_id,
        conversation_id,
        &snapshot,
        &delivery,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(subscription) = subscription_registry::by_id(&pair.subscription) else {
        return Ok(None);
    };
    if !subscription.windows.contains(&Window::Weekly) {
        return Ok(None);
    }
    let holds: Option<Json<Vec<HoldReason>>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    if !holds.is_some_and(|holds| {
        holds
            .0
            .iter()
            .any(|hold| is_weekly(hold, &pair.subscription, &pair.account))
    }) {
        return Ok(None);
    }
    let episode_id: Option<Uuid> = sqlx::query_scalar(
        "select id from quota_episodes
          where owner_id=$1 and subscription=$2 and account=$3
            and kind='weekly_reserve' and window_kind='weekly' and state='active'
          order by opened_at desc, id desc limit 1",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(episode_id) = episode_id else {
        return Ok(None);
    };
    let (conversation_generation, hold_generation) =
        crate::quota_store::current_hold_generation_in_tx(
            &mut *conn,
            owner_id,
            conversation_id,
            &weekly_key(&pair.subscription, &pair.account),
        )
        .await?;
    Ok(Some(ReserveHoldProof {
        conversation_id,
        subscription: pair.subscription,
        account: pair.account,
        episode_id,
        conversation_generation,
        hold_generation,
        effective_model: delivery.model.clone(),
        pending: delivery.pending,
    }))
}

/// Явная узкая инициализация эпизода для уже действующего проверяемого резерва
/// (например, после обновления со схемы без `quota_episodes`). Не читается обычным
/// GET и не создаёт разрешений: только заводит/находит активный эпизод пары по
/// авторитетному сроку, если в очереди есть текущее удержание резерва этой пары.
/// Старые отозванные grant и голые сроки не воскресают.
pub async fn initialize_reserve_episode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<ReserveHoldProof>, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(conversation_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if found.is_none() {
        return Err(CrunchError::NotFound);
    }
    let snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id)
        .await
        .map_err(CrunchError::Db)?;
    let Some(delivery) = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
        &mut *conn,
        &snapshot,
        conversation_id,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some((pair, _binding)) = spend_target_for_delivery_in_tx(
        &mut *conn,
        owner_id,
        conversation_id,
        &snapshot,
        &delivery,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(subscription) = subscription_registry::by_id(&pair.subscription) else {
        return Ok(None);
    };
    if !subscription.windows.contains(&Window::Weekly) {
        return Ok(None);
    }
    let has_hold: Option<Json<Vec<HoldReason>>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    if !has_hold.is_some_and(|holds| {
        holds
            .0
            .iter()
            .any(|hold| is_weekly(hold, &pair.subscription, &pair.account))
    }) {
        return Ok(None);
    }
    let (active, resets_at) = reserve_active_reset_in_tx(&mut *conn, &pair).await?;
    if !active {
        return Ok(None);
    }
    if resets_at.is_some_and(|at| at <= now) {
        return Ok(None);
    }
    if !limits::lock_provider_existing(&mut *conn, &pair.subscription, &pair.account).await? {
        return Ok(None);
    }
    // Перечитываем авторитетный срок уже под замком пары: между первым чтением
    // и замком окно могло смениться или резерв выключиться.
    let (active_locked, resets_locked) = reserve_active_reset_in_tx(&mut *conn, &pair).await?;
    if !active_locked || resets_locked.is_some_and(|at| at <= now) {
        return Ok(None);
    }
    if resets_locked != resets_at {
        return Err(CrunchError::InvalidState);
    }
    if !crate::quota_snapshot::snapshot_still_current_in_tx(&mut *conn, &snapshot).await? {
        return Err(CrunchError::InvalidState);
    }
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    let outcome: Result<Option<ReserveHoldProof>, CrunchError> = async {
        let episode = ensure_active_episode_in_tx(
            &mut savepoint,
            owner_id,
            &pair,
            EpisodeKind::WeeklyReserve,
            Window::Weekly,
            resets_at,
            now,
        )
        .await
        .map_err(|error| match error {
            crate::quota_store::QuotaStoreError::Db(error) => CrunchError::Db(error),
            _ => CrunchError::InvalidState,
        })?;
        let locked_holds: Option<Json<Vec<HoldReason>>> = sqlx::query_scalar(
            "select hold_reasons from queue_state where conversation_id=$1 for update",
        )
        .bind(conversation_id)
        .fetch_optional(&mut *savepoint)
        .await?;
        if !locked_holds.is_some_and(|holds| {
            holds
                .0
                .iter()
                .any(|hold| is_weekly(hold, &pair.subscription, &pair.account))
        }) {
            return Ok(None);
        }
        let fresh_snapshot = load_owner_snapshot_guarded(&mut savepoint, owner_id)
            .await
            .map_err(CrunchError::Db)?;
        if fresh_snapshot.guard() != snapshot.guard() {
            return Err(CrunchError::InvalidState);
        }
        let Some(fresh_delivery) = crate::limits_exemption::resolve_next_for_snapshot_in_tx(
            &mut savepoint,
            &fresh_snapshot,
            conversation_id,
        )
        .await?
        else {
            return Err(CrunchError::InvalidState);
        };
        let Some((fresh_pair, _)) = spend_target_for_delivery_in_tx(
            &mut savepoint,
            owner_id,
            conversation_id,
            &fresh_snapshot,
            &fresh_delivery,
        )
        .await?
        else {
            return Err(CrunchError::InvalidState);
        };
        if fresh_pair != pair
            || delivery_signature(&fresh_delivery) != delivery_signature(&delivery)
        {
            return Err(CrunchError::InvalidState);
        }
        let (still_active, still_reset) = reserve_active_reset_in_tx(&mut savepoint, &pair).await?;
        // Ожидание замков могло пересечь срок сброса: время запроса до срока не
        // доказывает, что окно ещё открыто. Перечитываем фактические часы БД.
        let final_now = fresh_now_in_tx(&mut savepoint, now).await?;
        if !still_active
            || still_reset.is_some_and(|at| at <= final_now)
            || still_reset != resets_at
        {
            return Err(CrunchError::InvalidState);
        }
        let (conversation_generation, hold_generation) =
            crate::quota_store::current_hold_generation_in_tx(
                &mut savepoint,
                owner_id,
                conversation_id,
                &weekly_key(&pair.subscription, &pair.account),
            )
            .await?;
        Ok(Some(ReserveHoldProof {
            conversation_id,
            subscription: pair.subscription.clone(),
            account: pair.account.clone(),
            episode_id: episode.id,
            conversation_generation,
            hold_generation,
            effective_model: delivery.model.clone(),
            pending: delivery.pending,
        }))
    }
    .await;
    match outcome {
        Ok(Some(proof)) => {
            savepoint.commit().await?;
            Ok(Some(proof))
        }
        Ok(None) => {
            savepoint.rollback().await?;
            Ok(None)
        }
        Err(error) => {
            let _ = savepoint.rollback().await;
            Err(error)
        }
    }
}

async fn spend_target_for_delivery_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    _snapshot: &QuotaSnapshot,
    delivery: &crate::limits_exemption::ResolvedDelivery,
) -> Result<Option<(QuotaPair, BindingIdentity)>, sqlx::Error> {
    match (&delivery.identity, delivery.binding()) {
        (QuotaIdentity::Subscription { pair, .. }, Some(binding)) => {
            Ok(Some(((*pair).clone(), binding.clone())))
        }
        _ => Ok(
            match legacy_native_target_in_tx(conn, id, delivery).await? {
                Some((owner, pair, binding)) if owner == owner_id => Some((pair, binding)),
                _ => None,
            },
        ),
    }
}

/// Точка входа фазы C с предъявленным доказательством показанного удержания:
/// проверяет эпизод, пару, модель, поколения разговора и причины под очередью.
pub async fn spend_reserve_for_hold_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    expected: &ReserveHoldProof,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<SpendOutcome, CrunchError> {
    spend_in_tx(
        conn,
        owner_id,
        conversation_id,
        None,
        Some(expected),
        now,
        correlation_id,
    )
    .await
}

/// Точка входа будущего API резерва фазы C по одному UUID эпизода (совместимость
/// прежних вызовов). Для защиты от смены модели/порога и повторного входа нужна
/// полная `ReserveHoldProof`; этот вход проверяет только текущий эпизод.
pub async fn spend_reserve_for_episode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    expected_episode_id: Uuid,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<SpendOutcome, CrunchError> {
    spend_in_tx(
        conn,
        owner_id,
        conversation_id,
        Some(expected_episode_id),
        None,
        now,
        correlation_id,
    )
    .await
}

type QuotaWindowUsageRow = (
    Option<i32>,
    Option<DateTime<Utc>>,
    Option<i32>,
    Option<DateTime<Utc>>,
    Option<i32>,
    Option<DateTime<Utc>>,
    Option<i32>,
    Option<DateTime<Utc>>,
);

/// Полное применимое окно пары: точное окно и его срок сброса. `None` — полного
/// окна нет. Срок `None` означает исчерпание без известного сброса.
pub(crate) async fn pair_full_quota_window_in_tx(
    conn: &mut PgConnection,
    pair: &QuotaPair,
    windows: &[Window],
    model: &str,
    now: DateTime<Utc>,
) -> Result<Option<(Window, Option<DateTime<Utc>>)>, sqlx::Error> {
    let row: Option<QuotaWindowUsageRow> = sqlx::query_as(
        "select five_hour_used_permille, five_hour_resets_at,
                weekly_used_permille, weekly_resets_at,
                monthly_used_permille, monthly_resets_at,
                weekly_fable_used_permille, weekly_fable_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((
        five_hour_used,
        five_hour_reset,
        weekly_used,
        weekly_reset,
        monthly_used,
        monthly_reset,
        fable_used,
        fable_reset,
    )) = row
    else {
        return Ok(None);
    };
    let checks = [
        (Window::FiveHour, five_hour_used, five_hour_reset),
        (Window::Weekly, weekly_used, weekly_reset),
        (Window::Monthly, monthly_used, monthly_reset),
        (Window::WeeklyFable, fable_used, fable_reset),
    ];
    Ok(checks.into_iter().find_map(|(window, used, reset)| {
        (windows.contains(&window)
            && window_applies_to_model(window, model)
            && used.unwrap_or(0) >= 1000
            && reset.is_none_or(|at| at > now))
        .then_some((window, reset))
    }))
}

pub(crate) async fn pair_full_quota_in_tx(
    conn: &mut PgConnection,
    pair: &QuotaPair,
    windows: &[Window],
    model: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    Ok(
        pair_full_quota_window_in_tx(conn, pair, windows, model, now)
            .await?
            .is_some(),
    )
}

async fn spend_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    expected_episode_id: Option<Uuid>,
    expected_proof: Option<&ReserveHoldProof>,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<SpendOutcome, CrunchError> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2")
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if found.is_none() {
        return if expected_proof.is_some() {
            Err(CrunchError::NotFound)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    if let Some(expected) = expected_proof
        && (expected.conversation_id != id
            || expected.subscription.is_empty()
            || expected.account.is_empty())
    {
        return Err(CrunchError::InvalidState);
    }
    let snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id)
        .await
        .map_err(CrunchError::Db)?;
    let Some(pre_delivery) =
        crate::limits_exemption::resolve_next_for_snapshot_in_tx(&mut *conn, &snapshot, id).await?
    else {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    };
    let Some((pre_pair, _)) =
        spend_target_for_delivery_in_tx(&mut *conn, owner_id, id, &snapshot, &pre_delivery).await?
    else {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    };
    let Some(subscription) = subscription_registry::by_id(&pre_pair.subscription) else {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    };
    if !subscription.windows.contains(&Window::Weekly) {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    limits::share_provider(conn, &pre_pair.subscription, &pre_pair.account).await?;
    let mut effective_now = fresh_now_in_tx(&mut *conn, now).await?;
    let (mut active, mut weekly_resets) = reserve_active_reset_in_tx(&mut *conn, &pre_pair).await?;
    if expected_proof.is_some() && !active {
        return Err(CrunchError::InvalidState);
    }
    if weekly_resets.is_some_and(|at| at.timestamp_micros() <= effective_now.timestamp_micros()) {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    if pair_full_quota_in_tx(
        &mut *conn,
        &pre_pair,
        subscription.windows,
        &pre_delivery.model,
        effective_now,
    )
    .await?
    {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    let pre_queue: Option<QueueReasonsRow> = sqlx::query_as(
        "select hold_reasons, pause_reasons from queue_state where conversation_id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((holds, pauses)) = &pre_queue
        && (manual_pause_blocks_reserve_in_tx(conn, id, &pauses.0).await?
            || queue_has_active_full_quota(
                &holds.0,
                &pauses.0,
                &pre_pair,
                &pre_delivery.harness,
                subscription.windows,
                &pre_delivery.model,
                effective_now,
            ))
    {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    let stored_pre = pre_queue.as_ref().is_some_and(|(holds, _)| {
        holds
            .0
            .iter()
            .any(|hold| is_weekly(hold, &pre_pair.subscription, &pre_pair.account))
    });
    let episode = if active || stored_pre {
        let episode = ensure_active_episode_in_tx(
            &mut *conn,
            owner_id,
            &pre_pair,
            EpisodeKind::WeeklyReserve,
            Window::Weekly,
            weekly_resets,
            effective_now,
        )
        .await
        .map_err(|error| match error {
            crate::quota_store::QuotaStoreError::Db(error) => CrunchError::Db(error),
            _ => CrunchError::InvalidState,
        })?;
        if let Some(expected) = expected_episode_id
            && episode.id != expected
        {
            return Err(CrunchError::InvalidState);
        }
        Some(episode)
    } else {
        if let Some(expected) = expected_episode_id {
            let current = sqlx::query_scalar::<_, Uuid>(
                "select id from quota_episodes
                  where owner_id=$1 and subscription=$2 and account=$3
                    and kind='weekly_reserve' and window_kind='weekly'
                    and state='active'",
            )
            .bind(owner_id)
            .bind(&pre_pair.subscription)
            .bind(&pre_pair.account)
            .fetch_optional(&mut *conn)
            .await?;
            if current != Some(expected) {
                return Err(CrunchError::InvalidState);
            }
        }
        None
    };
    let mut queue: LockedQueue =
        sqlx::query_as("select q.* from queue_state q join conversations c on c.id=q.conversation_id where c.id=$1 and c.owner_id=$2 for update of q")
        .bind(id)
        .bind(owner_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(CrunchError::NotFound)?;
    // Время и авторитетный срок перепроверяются уже после ожидания замков пары и
    // очереди: запрос мог простоять до смены окна или истечения резерва.
    effective_now = fresh_now_in_tx(&mut *conn, now).await?;
    let (latest_active, latest_resets) = reserve_active_reset_in_tx(&mut *conn, &pre_pair).await?;
    if expected_proof.is_some() && !latest_active {
        return Err(CrunchError::InvalidState);
    }
    if expected_proof.is_some() && latest_resets != weekly_resets {
        return Err(CrunchError::InvalidState);
    }
    active = latest_active;
    weekly_resets = latest_resets;
    if weekly_resets.is_some_and(|at| at.timestamp_micros() <= effective_now.timestamp_micros()) {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    if pair_full_quota_in_tx(
        &mut *conn,
        &pre_pair,
        subscription.windows,
        &pre_delivery.model,
        effective_now,
    )
    .await?
    {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    let fresh_snapshot = load_owner_snapshot_guarded(&mut *conn, owner_id)
        .await
        .map_err(CrunchError::Db)?;
    if fresh_snapshot.guard() != snapshot.guard() {
        return Err(CrunchError::InvalidState);
    }
    let Some(delivery) =
        crate::limits_exemption::resolve_next_for_snapshot_in_tx(&mut *conn, &fresh_snapshot, id)
            .await?
    else {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    };
    let Some((pair, binding)) =
        spend_target_for_delivery_in_tx(&mut *conn, owner_id, id, &fresh_snapshot, &delivery)
            .await?
    else {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    };
    if pair != pre_pair {
        return Err(CrunchError::InvalidState);
    }
    if manual_pause_blocks_reserve_in_tx(conn, id, &queue.pause_reasons.0).await?
        || queue_has_active_full_quota(
            &queue.hold_reasons.0,
            &queue.pause_reasons.0,
            &pair,
            &delivery.harness,
            subscription.windows,
            &delivery.model,
            effective_now,
        )
    {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    if let Some(expected) = expected_proof {
        let (current_conversation, current_hold) =
            crate::quota_store::current_hold_generation_in_tx(
                &mut *conn,
                owner_id,
                id,
                &weekly_key(&pair.subscription, &pair.account),
            )
            .await?;
        let state = crate::quota_store::conversation_state_in_tx(&mut *conn, owner_id, id).await?;
        let signature = delivery_signature(&delivery);
        let model_changed = !state.effective_key.is_empty() && state.effective_key != signature;
        if expected.subscription != pair.subscription
            || expected.account != pair.account
            || expected.effective_model != delivery.model
            || expected.conversation_generation != current_conversation
            || expected.hold_generation != current_hold
            || model_changed
        {
            return Err(CrunchError::InvalidState);
        }
    }
    if let Some(episode) = &episode
        && episode
            .resets_at
            .is_some_and(|at| at.timestamp_micros() <= effective_now.timestamp_micros())
    {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    let (conversation_generation, conversation_changed) =
        sync_delivery_generation_in_tx(&mut *conn, owner_id, id, &delivery, effective_now).await?;
    if let Some(expected) = expected_proof
        && (expected.conversation_generation != conversation_generation || conversation_changed)
    {
        return Err(CrunchError::InvalidState);
    }
    let (crunch, resume_pending): (bool, bool) = sqlx::query_as(
        "select crunch_enabled,resume_pending from conversations where id=$1 for no key update",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    // После замков состояния разговора и его строки время снова читается
    // авторитетно: ожидание могло пересечь срок резерва или исчерпание окна.
    let final_now = fresh_now_in_tx(&mut *conn, now).await?;
    if reserve_window_expired(weekly_resets, final_now)
        || pair_full_quota_in_tx(
            &mut *conn,
            &pair,
            subscription.windows,
            &delivery.model,
            final_now,
        )
        .await?
        || queue_has_active_full_quota(
            &queue.hold_reasons.0,
            &queue.pause_reasons.0,
            &pair,
            &delivery.harness,
            subscription.windows,
            &delivery.model,
            final_now,
        )
    {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    if let Some(episode) = &episode
        && reserve_window_expired(episode.resets_at, final_now)
    {
        return if expected_proof.is_some() {
            Err(CrunchError::InvalidState)
        } else {
            Ok(SpendOutcome::NotHeld)
        };
    }
    // Проверка снимка после блокировки очереди: модель/каталог не могли смениться
    // под замком, а старое доказательство отклоняется без нового разрешения.
    let validation =
        validate_reserve_grant_in_tx(&mut *conn, owner_id, id, &pair, &binding, final_now)
            .await
            .map_err(CrunchError::Db)?;
    let overridden = match validation {
        GrantValidation::Active(grant) => {
            if let Some(expected) = expected_episode_id
                && grant.episode_id != expected
            {
                return Err(CrunchError::InvalidState);
            }
            if let Some(expected) = expected_proof
                && grant.episode_id != expected.episode_id
            {
                return Err(CrunchError::InvalidState);
            }
            true
        }
        GrantValidation::Stale { .. } | GrantValidation::Missing => false,
    };
    let stored = queue.hold_reasons.0.iter().position(|hold| match hold {
        HoldReason::WeeklyReserve {
            provider, account, ..
        } => weekly_hold_matches_pair(provider, account, &pair),
        _ => false,
    });
    if expected_proof.is_some() && stored.is_none() {
        return Err(CrunchError::InvalidState);
    }
    if stored.is_none() && !(active && !overridden) {
        return Ok(if overridden {
            SpendOutcome::AlreadyContinued
        } else {
            SpendOutcome::NotHeld
        });
    }
    let Some(episode) = episode else {
        return Err(CrunchError::InvalidState);
    };
    if let Some(expected) = expected_episode_id
        && episode.id != expected
    {
        return Err(CrunchError::InvalidState);
    }
    if let Some(expected) = expected_proof
        && expected.episode_id != episode.id
    {
        return Err(CrunchError::InvalidState);
    }
    if let Some(i) = stored {
        queue.hold_reasons.0.remove(i);
        bump_hold_epoch_in_tx(
            &mut *conn,
            owner_id,
            id,
            &weekly_key(&pair.subscription, &pair.account),
            final_now,
        )
        .await?;
    }
    let until = weekly_resets
        .filter(|at| at.timestamp_micros() > final_now.timestamp_micros())
        .unwrap_or(final_now + TimeDelta::days(7));
    crate::quota_store::revoke_reserve_grants_for_pair_in_tx(
        &mut *conn, owner_id, id, &pair, "replaced", final_now,
    )
    .await
    .map_err(CrunchError::Db)?;
    grant_reserve_in_tx(
        &mut *conn,
        owner_id,
        &ReserveGrantRequest {
            conversation_id: id,
            pair: &pair,
            episode_id: episode.id,
            binding: &binding,
            expires_at: Some(until),
            now: final_now,
        },
    )
    .await
    .map_err(|error| match error {
        crate::quota_store::QuotaStoreError::Db(error) => CrunchError::Db(error),
        _ => CrunchError::InvalidState,
    })?;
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
    // «строка провайдера, эпизод, очередь»: его держат приём лимитов и пробуждение.
    let pauses: Option<Json<Vec<PauseReason>>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let protected = crate::quota_lifecycle::manual_pi_pause_keys_in_tx(
        &mut *conn,
        id,
        pauses.as_ref().map_or(&[], |pauses| pauses.0.as_slice()),
    )
    .await?;
    if pauses.as_ref().is_some_and(|pauses| {
        crate::quota_lifecycle::has_legacy_manual_pi_pause(&pauses.0, &protected)
    }) {
        return Err(CrunchError::InvalidState);
    }
    let pause_before = pauses.and_then(|p| {
        p.0.into_iter().find(|reason| {
            if crate::quota_lifecycle::is_manual_pi_pause(reason, &protected) {
                return false;
            }
            match reason {
                PauseReason::LimitReached {
                    provider: Some(provider),
                    window: Some(window),
                    ..
                } => {
                    window_from_wire(window).is_some()
                        && (limits::known_provider(provider)
                            || subscription_registry::by_id(provider).is_some())
                }
                _ => false,
            }
        })
    });
    let Some(pause_reason) = pause_before else {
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
    let PauseReason::LimitReached {
        provider: Some(provider),
        account,
        window: Some(window_text),
        resets_at: pause_resets,
        unmetered,
        ..
    } = pause_reason.clone()
    else {
        return Err(CrunchError::InvalidState);
    };
    let Some(window) = window_from_wire(&window_text) else {
        return Err(CrunchError::InvalidState);
    };
    limits::lock_provider(conn, &provider, &account).await?;
    let pair = if subscription_registry::by_id(&provider).is_some() {
        Some(QuotaPair::new(&provider, &account).map_err(|_| CrunchError::InvalidState)?)
    } else {
        None
    };
    let mut resets_at = pause_resets;
    let mut expected_subscription = None;
    let mut expected_legacy_model = None;
    let mut expected_outside_model = None;
    let mut episode_binding = None;
    // Срок общего эпизода — авторитет только для сопоставленной платной цели
    // подписки. Локальную паузу Outside (в том числе через физический провайдер)
    // и старый путь без доказанной модели не переводим на чужой общий эпизод.
    if pair.is_some() || unmetered {
        let (_, deliveries) = owner_deliveries_with_snapshot(&mut *conn, owner_id)
            .await
            .map_err(CrunchError::Db)?;
        let Some(delivery) = deliveries.get(&id) else {
            return Err(CrunchError::NotFound);
        };
        if unmetered {
            if !matches!(
                &delivery.identity,
                crate::quota_identity::QuotaIdentity::Outside { .. }
            ) {
                // Локальная пауза Outside не становится доказательством подписки
                // после смены модели или привязки.
                return Err(CrunchError::InvalidState);
            }
            expected_outside_model = Some(delivery.model.clone());
        } else if let Some(pair) = &pair {
            match &delivery.identity {
                crate::quota_identity::QuotaIdentity::Subscription {
                    pair: resolved_pair,
                    ..
                } if resolved_pair == pair => {
                    let binding = delivery
                        .binding()
                        .cloned()
                        .ok_or(CrunchError::InvalidState)?;
                    // Активный эпизод читается под замком пары до очереди: только
                    // его срок авторитетен для общего окна, а более старое действие
                    // не откатывает и не удлиняет уже исправленное окно.
                    let active: Option<Option<DateTime<Utc>>> = sqlx::query_scalar(
                        "select resets_at from quota_episodes
                          where owner_id=$1 and subscription=$2 and account=$3
                            and kind='quota' and window_kind=$4 and state='active'
                          for no key update",
                    )
                    .bind(owner_id)
                    .bind(&pair.subscription)
                    .bind(&pair.account)
                    .bind(window.as_str())
                    .fetch_optional(&mut *conn)
                    .await?;
                    resets_at = match active.flatten() {
                        // Текущий активный эпизод — единственный источник срока
                        // общего окна: сохранённая в паузе дата не является новым
                        // общим показанием.
                        Some(active) => Some(active),
                        // Без активного эпизода одноразовое продолжение опирается
                        // на срок паузы.
                        None => pause_resets,
                    };
                    let episode = ensure_active_episode_in_tx(
                        &mut *conn,
                        owner_id,
                        pair,
                        EpisodeKind::Quota,
                        window,
                        resets_at,
                        now,
                    )
                    .await
                    .map_err(|error| match error {
                        crate::quota_store::QuotaStoreError::Db(error) => CrunchError::Db(error),
                        _ => CrunchError::InvalidState,
                    })?;
                    expected_subscription = Some((binding.clone(), delivery.model.clone()));
                    episode_binding = Some(QuotaEpisodeBinding {
                        pair: pair.clone(),
                        binding,
                        episode_id: episode.id,
                        episode_kind: EpisodeKind::Quota,
                        window,
                    });
                }
                crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                    expected_legacy_model = Some(delivery.model.clone());
                }
                _ => return Err(CrunchError::InvalidState),
            }
        }
    }
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(CrunchError::NotFound)?;
    // Фактическая пауза и привязка перепроверяются под замком очереди: если между
    // чтением и замком их сменили, откатываем действие без побочных эффектов.
    let Some(position) = queue
        .pause_reasons
        .0
        .iter()
        .position(|reason| reason == &pause_reason)
    else {
        return Err(CrunchError::InvalidState);
    };
    let protected =
        crate::quota_lifecycle::manual_pi_pause_keys_in_tx(&mut *conn, id, &queue.pause_reasons.0)
            .await?;
    if crate::quota_lifecycle::is_manual_pi_pause(&pause_reason, &protected)
        || crate::quota_lifecycle::has_legacy_manual_pi_pause(&queue.pause_reasons.0, &protected)
    {
        return Err(CrunchError::InvalidState);
    }
    if expected_subscription.is_some()
        || expected_legacy_model.is_some()
        || expected_outside_model.is_some()
    {
        let (_, deliveries) = owner_deliveries_with_snapshot(&mut *conn, owner_id)
            .await
            .map_err(CrunchError::Db)?;
        let Some(delivery) = deliveries.get(&id) else {
            return Err(CrunchError::NotFound);
        };
        let same = if let Some((expected_binding, expected_model)) = &expected_subscription {
            match &delivery.identity {
                crate::quota_identity::QuotaIdentity::Subscription {
                    pair: resolved_pair,
                    ..
                } => {
                    pair.as_ref() == Some(resolved_pair)
                        && delivery.binding() == Some(expected_binding)
                        && &delivery.model == expected_model
                }
                _ => false,
            }
        } else if let Some(expected_model) = &expected_legacy_model {
            matches!(
                &delivery.identity,
                crate::quota_identity::QuotaIdentity::LegacyUnknown { .. }
            ) && &delivery.model == expected_model
        } else if let Some(expected_model) = &expected_outside_model {
            unmetered
                && matches!(
                    &delivery.identity,
                    crate::quota_identity::QuotaIdentity::Outside { .. }
                )
                && &delivery.model == expected_model
        } else {
            true
        };
        if !same {
            return Err(CrunchError::InvalidState);
        }
    }
    queue.pause_reasons.0.remove(position);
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
        episode_binding.as_ref(),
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
    now: DateTime<Utc>,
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
    let Some((job_id, raw_payload)) = job else {
        return Ok(CancelResumeOutcome::NotPending);
    };
    let reason_key = wake_reason_key_from_payload(&raw_payload);
    let payload: WakePayload =
        serde_json::from_value(raw_payload).map_err(|_| CrunchError::InvalidState)?;
    let Some(window) = window_from_wire(&payload.window) else {
        return Ok(CancelResumeOutcome::NotPending);
    };
    if (!limits::known_provider(&payload.provider)
        && subscription_registry::by_id(&payload.provider).is_none())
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
    // Отмена снимает собственное намерение причины: старые задания этой причины
    // больше не имеют права снять будущее удержание или продолжить разговор.
    bump_hold_epoch_in_tx(conn, owner_id, id, &reason_key, now).await?;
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
    sqlx::query("update conversations set resume_pending=false,resume_pending_until=null,resume_intent_generation=resume_intent_generation+case when resume_pending then 1 else 0 end,updated_at=clock_timestamp() where id=$1")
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
    let limits = LimitsConfig::default();
    Ok(request_poll_outcome_with_limits(
        pool,
        registry,
        &limits,
        provider,
        account,
        min_interval,
        false,
        now,
    )
    .await?
        == PollRequest::Sent)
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
    let limits = LimitsConfig::default();
    request_poll_outcome_with_limits(
        pool,
        registry,
        &limits,
        provider,
        account,
        min_interval,
        owner_refresh,
        now,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_poll_outcome_with_limits(
    pool: &PgPool,
    registry: &Registry,
    limits: &LimitsConfig,
    provider: &str,
    account: &str,
    min_interval: Duration,
    owner_refresh: bool,
    now: DateTime<Utc>,
) -> Result<PollRequest, sqlx::Error> {
    let named_owners: Vec<Uuid> = sqlx::query_scalar(
        "select owner_id from quota_pair_lifecycle
          where provider=$1 and account=$2 and mode='named'
          order by owner_id",
    )
    .bind(provider)
    .bind(account)
    .fetch_all(&mut *pool.acquire().await?)
    .await?;
    if !named_owners.is_empty() {
        let mut tx = crate::db::begin(pool).await?;
        for owner_id in named_owners {
            crate::go_usage::request_poll_with_interval_in_tx(
                &mut tx,
                owner_id,
                account,
                crate::go_usage::configured_floor(limits),
                now,
            )
            .await?;
        }
        tx.commit().await?;
        crate::go_usage::notify_poll_demand();
        return Ok(PollRequest::Sent);
    }
    let mut direct_requested = false;
    if provider == "opencode" {
        let declared_owners: Vec<Uuid> = sqlx::query_scalar(
            "select distinct m.owner_id from go_profile_sources s
               join machines m on m.id=s.machine_id
              where s.account=$1 and s.source_state='ready'
              order by m.owner_id",
        )
        .bind(account)
        .fetch_all(&mut *pool.acquire().await?)
        .await?;
        if !declared_owners.is_empty() {
            let mut tx = crate::db::begin(pool).await?;
            for owner_id in declared_owners {
                crate::go_usage::request_poll_with_interval_in_tx(
                    &mut tx,
                    owner_id,
                    account,
                    crate::go_usage::configured_floor(limits),
                    now,
                )
                .await?;
            }
            tx.commit().await?;
            crate::go_usage::notify_poll_demand();
            direct_requested = true;
        }
    }
    let machines =
        limits::offering_machines(&mut *pool.acquire().await?, provider, account).await?;
    let Some(channel) =
        limits::legacy_poll_channel(pool, registry, provider, account, machines).await?
    else {
        return Ok(if direct_requested {
            PollRequest::Sent
        } else {
            PollRequest::NoMachine
        });
    };
    crate::limits_boundary::dispatch_poll_limits(
        pool,
        registry,
        channel,
        provider,
        account,
        owner_refresh,
        min_interval,
        now,
        direct_requested,
    )
    .await
}

pub(crate) struct OwnerPollTarget<'a> {
    pub owner_id: Uuid,
    pub provider: &'a str,
    pub account: &'a str,
    pub direct_poll_enabled: bool,
}

/// Ручное обновление владельца: только его пары и точные provider/account.
/// Для ещё не переведённой пары прямой пробный спрос не заменяет обычный
/// запрос старого канала.
pub(crate) async fn request_poll_outcome_for_owner_with_limits(
    pool: &PgPool,
    registry: &Registry,
    limits: &LimitsConfig,
    target: OwnerPollTarget<'_>,
    min_interval: Duration,
    owner_refresh: bool,
    now: DateTime<Utc>,
) -> Result<PollRequest, sqlx::Error> {
    let OwnerPollTarget {
        owner_id,
        provider,
        account,
        direct_poll_enabled,
    } = target;
    if owner_id.is_nil() || !canterlot_proto::limits::valid_account(account) {
        return Ok(PollRequest::NoMachine);
    }
    let named: bool = sqlx::query_scalar(
        "select exists(select 1 from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3 and mode='named')",
    )
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_one(&mut *pool.acquire().await?)
    .await?;
    if named {
        if !direct_poll_enabled {
            return Ok(PollRequest::NoMachine);
        }
        let mut tx = crate::db::begin(pool).await?;
        crate::go_usage::request_poll_with_interval_in_tx(
            &mut tx,
            owner_id,
            account,
            crate::go_usage::configured_floor(limits),
            now,
        )
        .await?;
        tx.commit().await?;
        crate::go_usage::notify_poll_demand();
        return Ok(PollRequest::Sent);
    }
    let mut direct_requested = false;
    if provider == "opencode" && direct_poll_enabled {
        let declared: bool = sqlx::query_scalar(
            "select exists(
               select 1 from go_profile_sources s
                 join machines m on m.id=s.machine_id
                where m.owner_id=$1 and s.account=$2 and s.source_state='ready')",
        )
        .bind(owner_id)
        .bind(account)
        .fetch_one(&mut *pool.acquire().await?)
        .await?;
        if declared {
            let mut tx = crate::db::begin(pool).await?;
            crate::go_usage::request_poll_with_interval_in_tx(
                &mut tx,
                owner_id,
                account,
                crate::go_usage::configured_floor(limits),
                now,
            )
            .await?;
            tx.commit().await?;
            crate::go_usage::notify_poll_demand();
            direct_requested = true;
        }
    }
    let machines: Vec<Uuid> = limits::offerings(&mut *pool.acquire().await?, Some(owner_id), None)
        .await?
        .into_iter()
        .filter(|offering| offering.provider == provider && offering.account == account)
        .map(|offering| offering.machine_id)
        .collect();
    let Some(channel) =
        limits::legacy_poll_channel(pool, registry, provider, account, machines).await?
    else {
        return Ok(if direct_requested {
            PollRequest::Sent
        } else {
            PollRequest::NoMachine
        });
    };
    crate::limits_boundary::dispatch_poll_limits(
        pool,
        registry,
        channel,
        provider,
        account,
        owner_refresh,
        min_interval,
        now,
        direct_requested,
    )
    .await
}

pub(crate) async fn clear_resume_in_tx(
    conn: &mut PgConnection,
    id: Uuid,
    expired_at: Option<DateTime<Utc>>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let changed: Option<(bool, Option<DateTime<Utc>>)> = sqlx::query_as("update conversations set resume_pending=false,resume_pending_until=null,resume_intent_generation=resume_intent_generation+1 where id=$1 and resume_pending and ($2::timestamptz is null or resume_pending_until <= $2) returning crunch_enabled,reserve_override_until")
        .bind(id).bind(expired_at).fetch_optional(&mut *conn).await?;
    if let Some((enabled, until)) = changed {
        append(conn,id,"crunch_changed",None,json!({"enabled":enabled,"resume_pending":false,"reserve_override_until":until.map(wire)}),correlation_id).await?;
    }
    Ok(())
}

pub(crate) async fn expire_pending(pool: &PgPool, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    #[cfg(test)]
    crate::scheduler::sweep_faults::check(true)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_snapshot_reread_takes_first_value_or_reports_busy() {
        assert_eq!(
            finish_snapshot_rereads(vec![None, Some(7), Some(9)]).unwrap(),
            7
        );
        let error = finish_snapshot_rereads(vec![None::<i32>; 4]).unwrap_err();
        assert!(matches!(
            error,
            sqlx::Error::Protocol(ref message) if message.as_str() == MODEL_SNAPSHOT_BUSY
        ));
    }

    #[test]
    fn final_spend_cutoff_revalidates_expiry_after_later_locks() {
        let at = |ms: i64| DateTime::from_timestamp_millis(ms).unwrap();
        let requested = at(1_000);
        let after_pair = at(1_010);
        let after_conversation_locks = at(1_020);
        let reset = at(1_015);
        let early = spend_cutoff(requested, after_pair);
        assert!(!reserve_window_expired(Some(reset), early));
        let late = spend_cutoff(requested, after_conversation_locks);
        assert!(reserve_window_expired(Some(reset), late));
        assert!(!reserve_window_expired(
            Some(reset),
            reset - TimeDelta::microseconds(1)
        ));
        assert!(reserve_window_expired(Some(reset), reset));
    }
}
