//! Долговечные помощники общей квоты: ручные привязки владельца с ревизией,
//! поколения ключей, неизменяемое назначение выдачи и эпизоды удержаний,
//! разрешений резерва и проверок пробуждения.
//!
//! Все функции работают внутри транзакции вызывающего и не делают сетевых
//! вызовов. Порядок блокировок: писатель настроек держит `lock_owner`, затем
//! строку `quota_owner_state`; запись выдачи, разрешения и пробуждения идёт под
//! уже взятыми замками пары и очереди разговора и сама чужие пары не запирает.
//! Изменение привязки/каталога/правил поднимает поколение ровно затронутых
//! ключей (или общее поколение правил владельца), после чего старые снимки
//! привязки, разрешения и пробуждения становятся устаревшими.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::limits::Window;
use crate::quota_identity::{
    BindingIdentity, BindingKey, BindingOverride, BindingTarget, BindingValidationError,
    ModelEvidence, ProviderGroup, QuotaIdentity, QuotaPair, ResolveQuery, key_present,
    validate_key, validate_target,
};
use crate::subscription_registry;

#[derive(Debug, thiserror::Error)]
pub enum QuotaStoreError {
    #[error("stale binding revision {current}")]
    StaleRevision { current: i64 },
    #[error("binding validation failed: {0}")]
    InvalidBinding(#[from] BindingValidationError),
    #[error("invalid quota record: {0}")]
    Invalid(&'static str),
    #[error("quota record not found")]
    NotFound,
    #[error("stale binding identity")]
    StaleBinding,
    #[error("stale quota config")]
    StaleConfig,
    #[error("stale quota episode")]
    StaleEpisode,
    #[error("dispatch is not a legal first claim: {0}")]
    NotFirstClaim(&'static str),
    #[error("quota snapshot changed while reading")]
    SnapshotChanged,
    #[error("immutable dispatch assignment conflict")]
    AssignmentConflict,
    #[error("immutable wake recheck conflict")]
    WakeConflict,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

fn invalid_row() -> sqlx::Error {
    sqlx::Error::Protocol("invalid quota row".into())
}

fn micros(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(at.timestamp_micros()).unwrap_or(at)
}

fn parse_window(value: &str) -> Option<Window> {
    match value {
        "five_hour" => Some(Window::FiveHour),
        "weekly" => Some(Window::Weekly),
        "monthly" => Some(Window::Monthly),
        "weekly_fable" => Some(Window::WeeklyFable),
        _ => None,
    }
}

fn parse_evidence(value: &str) -> Option<ModelEvidence> {
    match value {
        "confirmed" => Some(ModelEvidence::Confirmed),
        "pending_listed" => Some(ModelEvidence::PendingListed),
        "pending_unlisted" => Some(ModelEvidence::PendingUnlisted),
        "legacy" => Some(ModelEvidence::Legacy),
        _ => None,
    }
}

fn evidence_storage(evidence: ModelEvidence) -> &'static str {
    match evidence {
        ModelEvidence::Confirmed => "confirmed",
        ModelEvidence::PendingListed => "pending_listed",
        ModelEvidence::PendingUnlisted => "pending_unlisted",
        ModelEvidence::Legacy => "legacy",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpisodeKind {
    Quota,
    WeeklyReserve,
}

impl EpisodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quota => "quota",
            Self::WeeklyReserve => "weekly_reserve",
        }
    }
}

fn parse_episode_kind(value: &str) -> Option<EpisodeKind> {
    match value {
        "quota" => Some(EpisodeKind::Quota),
        "weekly_reserve" => Some(EpisodeKind::WeeklyReserve),
        _ => None,
    }
}

fn validate_pair_window(pair: &QuotaPair, window: Window) -> Result<(), QuotaStoreError> {
    pair.validate()
        .map_err(|_| QuotaStoreError::Invalid("invalid quota pair"))?;
    let subscription = subscription_registry::by_id(&pair.subscription)
        .ok_or(QuotaStoreError::Invalid("unknown quota subscription"))?;
    if !subscription.windows.contains(&window) {
        return Err(QuotaStoreError::Invalid(
            "window is not provided by the subscription",
        ));
    }
    Ok(())
}

async fn owner_config_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select coalesce((select config_generation from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await
}

async fn ensure_owner_state_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<(i64, i64), sqlx::Error> {
    sqlx::query(
        "insert into quota_owner_state(owner_id) values($1)
         on conflict (owner_id) do nothing",
    )
    .bind(owner_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query_as(
        "select binding_revision, config_generation
           from quota_owner_state where owner_id=$1 for update",
    )
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await
}

async fn bump_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &BindingKey,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "insert into quota_binding_generations
           (owner_id, machine_id, harness, group_kind, provider_group, generation, updated_at)
         values($1,$2,$3,$4,$5,1,clock_timestamp())
         on conflict (owner_id, machine_id, harness, group_kind, provider_group)
         do update set generation=quota_binding_generations.generation+1,
                       updated_at=clock_timestamp()
         returning generation",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .bind(key.group.kind())
    .bind(key.group.value())
    .fetch_one(&mut *conn)
    .await
}

/// Поднять поколение одного ключа. Вызывающий держит замок владельца, если это
/// писатель настроек/каталога; под очередью чужие пары не запираются.
pub async fn bump_binding_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &BindingKey,
) -> Result<i64, QuotaStoreError> {
    key.validate()
        .map_err(|_| QuotaStoreError::InvalidBinding(BindingValidationError::InvalidKey))?;
    Ok(bump_generation_in_tx(&mut *conn, owner_id, key).await?)
}

/// Поднять поколения нескольких ключей по возрастанию, без повторов.
pub async fn bump_binding_generations_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    keys: &[BindingKey],
) -> Result<Vec<(BindingKey, i64)>, QuotaStoreError> {
    let mut sorted = keys.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out = Vec::with_capacity(sorted.len());
    for key in sorted {
        let generation = bump_binding_generation_in_tx(&mut *conn, owner_id, &key).await?;
        out.push((key, generation));
    }
    Ok(out)
}

/// Поднять общее поколение правил/каталога владельца. Вызывающий держит замок
/// владельца до очередей; старые разрешения и пробуждения становятся устаревшими.
pub async fn bump_config_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "insert into quota_owner_state(owner_id, config_generation)
         values($1, 1)
         on conflict (owner_id)
         do update set config_generation=quota_owner_state.config_generation+1,
                       updated_at=clock_timestamp()
         returning config_generation",
    )
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await
}

async fn current_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &BindingKey,
) -> Result<i64, sqlx::Error> {
    Ok(sqlx::query_scalar(
        "select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind=$4 and provider_group=$5",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .bind(key.group.kind())
    .bind(key.group.value())
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(0))
}

async fn current_override_revision_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &BindingKey,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "select revision from quota_binding_overrides
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind=$4 and provider_group=$5",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .bind(key.group.kind())
    .bind(key.group.value())
    .fetch_optional(&mut *conn)
    .await
}

/// Сохранённое поколение разговора и его последняя эффективная идентичность.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationState {
    pub hold_generation: i64,
    pub effective_key: String,
}

pub async fn conversation_state_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<ConversationState, sqlx::Error> {
    let row: Option<(i64, String)> = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1 and owner_id=$2",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        Some((hold_generation, effective_key)) => ConversationState {
            hold_generation,
            effective_key,
        },
        None => ConversationState {
            hold_generation: 0,
            effective_key: String::new(),
        },
    })
}

/// Чистое правило поколения разговора: отсутствующая строка и первое заполнение
/// дают ноль без скачка, пустая сохранённая запись дописывается без скачка, та же
/// подпись подтверждается, другая — поднимает поколение ровно на единицу.
pub(crate) fn next_conversation_generation(
    effective_key: &str,
    stored: Option<(&str, i64)>,
) -> (i64, bool) {
    match stored {
        None => (0, false),
        Some(("", generation)) => (generation, false),
        Some((key, generation)) if key == effective_key => (generation, false),
        Some((_, generation)) => (generation.saturating_add(1), true),
    }
}

/// Ротация поколения разговора при смене привязки: даже первое заполнение и
/// возврат к той же эффективной паре обязаны отличаться от прежнего доказательства.
pub(crate) fn next_binding_change_generation(
    _effective_key: &str,
    stored: Option<(&str, i64)>,
) -> (i64, bool) {
    let generation = stored.map_or(0, |(_, generation)| generation);
    (generation.saturating_add(1), true)
}

/// Запомнить эффективную идентичность разговора и поднять поколение при реальной
/// смене модели/цели/привязки. Первое заполнение и подтверждение той же ожидающей
/// модели поколение не меняют. Вызывающий держит очередь разговора.
pub async fn sync_conversation_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    effective_key: &str,
    now: DateTime<Utc>,
) -> Result<(i64, bool), sqlx::Error> {
    let now = micros(now);
    sqlx::query(
        "insert into quota_conversation_state
           (conversation_id, owner_id, hold_generation, effective_key, updated_at)
         values($1,$2,0,$3,$4)
         on conflict (conversation_id) do nothing",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(effective_key)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let (generation, stored): (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1 and owner_id=$2 for update",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await?;
    let (next_generation, changed) =
        next_conversation_generation(effective_key, Some((stored.as_str(), generation)));
    if stored.is_empty() {
        sqlx::query(
            "update quota_conversation_state
                set effective_key=$3, updated_at=$4
              where conversation_id=$1 and owner_id=$2",
        )
        .bind(conversation_id)
        .bind(owner_id)
        .bind(effective_key)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        return Ok((next_generation, false));
    }
    if changed {
        sqlx::query(
            "update quota_conversation_state
                set hold_generation=$3, effective_key=$4, updated_at=$5
              where conversation_id=$1 and owner_id=$2",
        )
        .bind(conversation_id)
        .bind(owner_id)
        .bind(next_generation)
        .bind(effective_key)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        return Ok((next_generation, true));
    }
    Ok((next_generation, false))
}

/// Ключ причины недельного резерва: тот же, что в нагрузке задания пробуждения.
pub fn weekly_reason_key(provider: &str, account: &str) -> String {
    if account == canterlot_proto::limits::OWNER_ACCOUNT {
        format!("weekly:{provider}")
    } else {
        format!("weekly:{provider}@{account}")
    }
}

/// Записать новую эффективную идентичность и всегда поднять поколение разговора:
/// смена привязки меняет личность ожидания, даже если пара осталась прежней.
pub(crate) async fn rotate_conversation_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    effective_key: &str,
    now: DateTime<Utc>,
) -> Result<(i64, bool), sqlx::Error> {
    let now = micros(now);
    let generation: i64 = sqlx::query_scalar(
        "insert into quota_conversation_state
           (conversation_id, owner_id, hold_generation, effective_key, updated_at)
         values($1,$2,1,$3,$4)
         on conflict (conversation_id) do update set
           hold_generation=quota_conversation_state.hold_generation+1,
           effective_key=excluded.effective_key,
           updated_at=excluded.updated_at
         returning hold_generation",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(effective_key)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok((generation, true))
}

/// Текущие поколения разговора и его причины ожидания; отсутствие строки равно нулю.
pub async fn current_hold_generation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    reason_key: &str,
) -> Result<(i64, i64), sqlx::Error> {
    let conversation: i64 = sqlx::query_scalar(
        "select coalesce((select hold_generation from quota_conversation_state
                           where conversation_id=$1 and owner_id=$2), 0)",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await?;
    let hold: i64 = sqlx::query_scalar(
        "select coalesce((select generation from quota_hold_epochs
                           where conversation_id=$1 and owner_id=$2 and reason_key=$3), 0)",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(reason_key)
    .fetch_one(&mut *conn)
    .await?;
    Ok((conversation, hold))
}

/// Новое поколение конкретной причины ожидания разговора.
pub async fn bump_hold_epoch_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    reason_key: &str,
    now: DateTime<Utc>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "insert into quota_hold_epochs
           (owner_id, conversation_id, reason_key, generation, updated_at)
         values($1,$2,$3,1,$4)
         on conflict (conversation_id, reason_key)
         do update set generation=quota_hold_epochs.generation+1,
                       updated_at=excluded.updated_at
         returning generation",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(reason_key)
    .bind(micros(now))
    .fetch_one(&mut *conn)
    .await
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeEpoch {
    pub job_id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub reason_key: String,
    pub conversation_generation: i64,
    pub hold_generation: i64,
    pub intent_generation: i64,
}

fn wake_epoch_from_row(row: &sqlx::postgres::PgRow) -> Result<WakeEpoch, sqlx::Error> {
    Ok(WakeEpoch {
        job_id: row.try_get("job_id")?,
        owner_id: row.try_get("owner_id")?,
        conversation_id: row.try_get("conversation_id")?,
        reason_key: row.try_get("reason_key")?,
        conversation_generation: row.try_get("conversation_generation")?,
        hold_generation: row.try_get("hold_generation")?,
        intent_generation: row.try_get("intent_generation")?,
    })
}

pub async fn wake_epoch_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
) -> Result<Option<WakeEpoch>, sqlx::Error> {
    let row: Option<sqlx::postgres::PgRow> =
        sqlx::query("select * from quota_wake_epochs where job_id=$1")
            .bind(job_id)
            .fetch_optional(&mut *conn)
            .await?;
    row.as_ref().map(wake_epoch_from_row).transpose()
}

/// Записать (или обновить) доказательство поколения для задания пробуждения.
pub async fn record_wake_epoch_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    job_id: Uuid,
    reason_key: &str,
    now: DateTime<Utc>,
) -> Result<WakeEpoch, sqlx::Error> {
    let (conversation_generation, hold_generation) =
        current_hold_generation_in_tx(&mut *conn, owner_id, conversation_id, reason_key).await?;
    let intent_generation: i64 =
        sqlx::query_scalar("select resume_intent_generation from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let epoch = WakeEpoch {
        job_id,
        owner_id,
        conversation_id,
        reason_key: reason_key.to_owned(),
        conversation_generation,
        hold_generation,
        intent_generation,
    };
    sqlx::query(
        "insert into quota_wake_epochs
           (job_id, owner_id, conversation_id, reason_key,
            conversation_generation, hold_generation, intent_generation, created_at)
         values($1,$2,$3,$4,$5,$6,$7,$8)
         on conflict (job_id) do update set
           owner_id=excluded.owner_id,
           conversation_id=excluded.conversation_id,
           reason_key=excluded.reason_key,
           conversation_generation=excluded.conversation_generation,
           hold_generation=excluded.hold_generation,
           intent_generation=excluded.intent_generation,
           created_at=excluded.created_at",
    )
    .bind(epoch.job_id)
    .bind(owner_id)
    .bind(conversation_id)
    .bind(&epoch.reason_key)
    .bind(epoch.conversation_generation)
    .bind(epoch.hold_generation)
    .bind(epoch.intent_generation)
    .bind(micros(now))
    .execute(&mut *conn)
    .await?;
    Ok(epoch)
}

pub(crate) fn hold_matches_reason_key(hold: &crate::model::HoldReason, reason_key: &str) -> bool {
    match hold {
        crate::model::HoldReason::QuotaExhausted {
            provider,
            account,
            window,
            ..
        } => {
            let key = if account == canterlot_proto::limits::OWNER_ACCOUNT {
                format!("quota:{provider}:{window}")
            } else {
                format!("quota:{provider}@{account}:{window}")
            };
            key == reason_key
        }
        crate::model::HoldReason::WeeklyReserve {
            provider, account, ..
        } => {
            let key = weekly_reason_key(provider, account);
            key == reason_key
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeEpochCheck {
    Current,
    Stale,
    NotRecorded,
}

/// Чистое правило проверки задания пробуждения по поколениям: используется и
/// транзакционной проверкой, и предпросмотром (с поколением после синхронизации
/// эффективной подписи), чтобы обе стороны видели один и тот же Current/Stale.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wake_epoch_verdict(
    epoch: Option<&WakeEpoch>,
    owner_id: Uuid,
    conversation_id: Uuid,
    job_id: Uuid,
    reason_key: &str,
    conversation_generation: i64,
    hold_generation: i64,
    intent_generation: i64,
    active_hold: bool,
) -> WakeEpochCheck {
    if let Some(epoch) = epoch {
        if epoch.owner_id != owner_id
            || epoch.conversation_id != conversation_id
            || epoch.job_id != job_id
            || epoch.reason_key != reason_key
        {
            return WakeEpochCheck::Stale;
        }
        return if epoch.conversation_generation == conversation_generation
            && epoch.hold_generation == hold_generation
            && (!reason_key.starts_with("weekly:") || epoch.intent_generation == intent_generation)
        {
            WakeEpochCheck::Current
        } else {
            WakeEpochCheck::Stale
        };
    }
    if reason_key.starts_with("weekly:") && (conversation_generation != 0 || intent_generation != 0)
    {
        // Старое проверенное задание без эпохи не может потратить новый
        // намеренный resume после реальной смены модели/цели и возврата,
        // а также после отзыва или замены намерения продолжить.
        return WakeEpochCheck::Stale;
    }
    if hold_generation == 0 {
        return WakeEpochCheck::NotRecorded;
    }
    if active_hold {
        WakeEpochCheck::Stale
    } else {
        WakeEpochCheck::NotRecorded
    }
}

/// То же правило с признаком проверенного старого удержания Pi/Kimi: такое
/// задание без эпохи принадлежит прежней личности разговора и после её смены
/// устаревает, но удержание остаётся и получает новый проверяющий таймер.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wake_epoch_verdict_with_legacy(
    epoch: Option<&WakeEpoch>,
    owner_id: Uuid,
    conversation_id: Uuid,
    job_id: Uuid,
    reason_key: &str,
    conversation_generation: i64,
    hold_generation: i64,
    intent_generation: i64,
    active_hold: bool,
    legacy_preserved: bool,
) -> WakeEpochCheck {
    if legacy_preserved
        && epoch.is_none()
        && !reason_key.starts_with("weekly:")
        && conversation_generation != 0
    {
        return WakeEpochCheck::Stale;
    }
    wake_epoch_verdict(
        epoch,
        owner_id,
        conversation_id,
        job_id,
        reason_key,
        conversation_generation,
        hold_generation,
        intent_generation,
        active_hold,
    )
}

pub async fn wake_epoch_matches_current_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    job_id: Uuid,
    reason_key: &str,
) -> Result<WakeEpochCheck, sqlx::Error> {
    wake_epoch_matches_current_with_legacy_in_tx(
        conn,
        owner_id,
        conversation_id,
        job_id,
        reason_key,
        false,
    )
    .await
}

pub(crate) async fn wake_epoch_matches_current_with_legacy_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    job_id: Uuid,
    reason_key: &str,
    legacy_preserved: bool,
) -> Result<WakeEpochCheck, sqlx::Error> {
    let intent_generation: i64 =
        sqlx::query_scalar("select resume_intent_generation from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let epoch = wake_epoch_in_tx(&mut *conn, job_id).await?;
    let (conversation_generation, hold_generation) =
        current_hold_generation_in_tx(&mut *conn, owner_id, conversation_id, reason_key).await?;
    let active_hold = if epoch.is_none() && hold_generation != 0 {
        let rows: Option<sqlx::types::Json<Vec<crate::model::HoldReason>>> =
            sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
                .bind(conversation_id)
                .fetch_optional(&mut *conn)
                .await?;
        rows.is_some_and(|holds| {
            holds
                .0
                .iter()
                .any(|hold| hold_matches_reason_key(hold, reason_key))
        })
    } else {
        false
    };
    Ok(wake_epoch_verdict_with_legacy(
        epoch.as_ref(),
        owner_id,
        conversation_id,
        job_id,
        reason_key,
        conversation_generation,
        hold_generation,
        intent_generation,
        active_hold,
        legacy_preserved,
    ))
}

fn check_binding_shape(owner_id: Uuid, binding: &BindingIdentity) -> Result<(), QuotaStoreError> {
    if binding.owner_id != owner_id {
        return Err(QuotaStoreError::StaleBinding);
    }
    binding
        .key()
        .validate()
        .map_err(|_| QuotaStoreError::InvalidBinding(BindingValidationError::InvalidKey))?;
    if !canterlot_proto::limits::valid_account(&binding.physical_account)
        || binding.generation < 0
        || binding
            .override_revision
            .is_some_and(|revision| revision <= 0)
    {
        return Err(QuotaStoreError::Invalid("invalid binding identity"));
    }
    Ok(())
}

async fn check_binding_current_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    binding: &BindingIdentity,
) -> Result<(), QuotaStoreError> {
    check_binding_shape(owner_id, binding)?;
    let key = binding.key();
    let generation = current_generation_in_tx(&mut *conn, owner_id, &key).await?;
    let override_revision = current_override_revision_in_tx(&mut *conn, owner_id, &key).await?;
    if generation != binding.generation || override_revision != binding.override_revision {
        return Err(QuotaStoreError::StaleBinding);
    }
    Ok(())
}

fn parse_target(
    target_kind: &str,
    subscription: Option<String>,
    account: Option<String>,
) -> Result<BindingTarget, sqlx::Error> {
    match target_kind {
        "pair" => {
            let subscription = subscription.ok_or_else(invalid_row)?;
            let account = account.ok_or_else(invalid_row)?;
            let pair = QuotaPair::new(subscription, account).map_err(|_| invalid_row())?;
            Ok(BindingTarget::Pair(pair))
        }
        "outside" => Ok(BindingTarget::Outside),
        _ => Err(invalid_row()),
    }
}

async fn load_override_by_key_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &BindingKey,
) -> Result<Option<BindingOverride>, sqlx::Error> {
    let row: Option<(String, Option<String>, Option<String>, i64)> = sqlx::query_as(
        "select target_kind, target_subscription, target_account, revision
           from quota_binding_overrides
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind=$4 and provider_group=$5",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .bind(key.group.kind())
    .bind(key.group.value())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|(kind, subscription, account, revision)| {
        Ok(BindingOverride {
            key: key.clone(),
            target: parse_target(&kind, subscription, account)?,
            revision,
        })
    })
    .transpose()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideChange {
    pub key: BindingKey,
    pub revision: i64,
    pub previous: Option<BindingOverride>,
    pub current: Option<BindingOverride>,
    pub generation: i64,
}

/// Строгая запись ручной привязки под замком владельца: ревизия сверяется до
/// проверки цели, ключ и цель обязаны существовать в снимке владельца, нативный
/// источник нельзя отвязать или перенаправить.
pub async fn set_override_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &BindingKey,
    target: &BindingTarget,
    expected_revision: i64,
) -> Result<OverrideChange, QuotaStoreError> {
    crate::conversations::lock_owner(&mut *conn, owner_id).await?;
    let (current_revision, _) = ensure_owner_state_in_tx(&mut *conn, owner_id).await?;
    if expected_revision != current_revision {
        return Err(QuotaStoreError::StaleRevision {
            current: current_revision,
        });
    }
    let snapshot = crate::quota_snapshot::load_snapshot_in_tx(&mut *conn, owner_id).await?;
    validate_key(&snapshot, key)?;
    validate_target(&snapshot, key, target)?;
    let previous = snapshot.overrides.get(key).cloned();
    let revision: i64 = sqlx::query_scalar(
        "update quota_owner_state
            set binding_revision=binding_revision+1, updated_at=clock_timestamp()
          where owner_id=$1 returning binding_revision",
    )
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await?;
    let (target_kind, target_subscription, target_account) = match target {
        BindingTarget::Pair(pair) => (
            "pair",
            Some(pair.subscription.as_str()),
            Some(pair.account.as_str()),
        ),
        BindingTarget::Outside => ("outside", None, None),
    };
    sqlx::query(
        "insert into quota_binding_overrides
           (owner_id, machine_id, harness, group_kind, provider_group,
            target_kind, target_subscription, target_account, revision, updated_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,clock_timestamp())
         on conflict (owner_id, machine_id, harness, group_kind, provider_group)
         do update set target_kind=excluded.target_kind,
                       target_subscription=excluded.target_subscription,
                       target_account=excluded.target_account,
                       revision=excluded.revision,
                       updated_at=excluded.updated_at",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .bind(key.group.kind())
    .bind(key.group.value())
    .bind(target_kind)
    .bind(target_subscription)
    .bind(target_account)
    .bind(revision)
    .execute(&mut *conn)
    .await?;
    let generation = bump_generation_in_tx(&mut *conn, owner_id, key).await?;
    Ok(OverrideChange {
        key: key.clone(),
        revision,
        previous,
        current: Some(BindingOverride {
            key: key.clone(),
            target: target.clone(),
            revision,
        }),
        generation,
    })
}

/// Сброс ручной привязки к авто. Ревизия растёт и здесь, поэтому старая вкладка
/// не может записать правило поверх сброса. Осиротевший ключ сбрасывается без
/// проверки каталога; чужую машину сбросить нельзя.
pub async fn reset_override_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &BindingKey,
    expected_revision: i64,
) -> Result<OverrideChange, QuotaStoreError> {
    crate::conversations::lock_owner(&mut *conn, owner_id).await?;
    let (current_revision, _) = ensure_owner_state_in_tx(&mut *conn, owner_id).await?;
    if expected_revision != current_revision {
        return Err(QuotaStoreError::StaleRevision {
            current: current_revision,
        });
    }
    key.validate()
        .map_err(|_| QuotaStoreError::InvalidBinding(BindingValidationError::InvalidKey))?;
    let machine_owner: Option<Uuid> =
        sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(key.machine_id)
            .fetch_optional(&mut *conn)
            .await?;
    if machine_owner.is_some_and(|owner| owner != owner_id) {
        return Err(QuotaStoreError::InvalidBinding(
            BindingValidationError::ForeignMachine,
        ));
    }
    let previous = load_override_by_key_in_tx(&mut *conn, owner_id, key).await?;
    let revision: i64 = sqlx::query_scalar(
        "update quota_owner_state
            set binding_revision=binding_revision+1, updated_at=clock_timestamp()
          where owner_id=$1 returning binding_revision",
    )
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "delete from quota_binding_overrides
          where owner_id=$1 and machine_id=$2 and harness=$3
            and group_kind=$4 and provider_group=$5",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .bind(key.group.kind())
    .bind(key.group.value())
    .execute(&mut *conn)
    .await?;
    let generation = bump_generation_in_tx(&mut *conn, owner_id, key).await?;
    Ok(OverrideChange {
        key: key.clone(),
        revision,
        previous,
        current: None,
        generation,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchAssignment {
    pub owner_id: Uuid,
    pub command_id: Uuid,
    pub dispatch_attempt: i32,
    pub conversation_id: Uuid,
    pub machine_id: Uuid,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    pub harness: String,
    pub group: ProviderGroup,
    pub physical_account: String,
    pub sent_model: String,
    pub model_evidence: ModelEvidence,
    pub target: BindingTarget,
    pub binding: BindingIdentity,
    pub config_generation: i64,
    pub episode_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignmentRecord {
    Created(DispatchAssignment),
    Replayed(DispatchAssignment),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandAssignment {
    Unique(Box<DispatchAssignment>),
    Missing,
    Ambiguous,
}

fn assignment_from_row(row: &sqlx::postgres::PgRow) -> Result<DispatchAssignment, sqlx::Error> {
    let machine_id: Uuid = row.try_get("machine_id")?;
    let harness: String = row.try_get("harness")?;
    let group_kind: String = row.try_get("group_kind")?;
    let provider_group: String = row.try_get("provider_group")?;
    let group = ProviderGroup::parse(&group_kind, &provider_group).ok_or_else(invalid_row)?;
    let physical_account: String = row.try_get("physical_account")?;
    let binding_generation: i64 = row.try_get("binding_generation")?;
    let override_revision: Option<i64> = row.try_get("override_revision")?;
    let owner_id: Uuid = row.try_get("owner_id")?;
    let target_kind: String = row.try_get("target_kind")?;
    let subscription: Option<String> = row.try_get("subscription")?;
    let account: Option<String> = row.try_get("account")?;
    let target = parse_target(&target_kind, subscription, account)?;
    Ok(DispatchAssignment {
        owner_id,
        command_id: row.try_get("command_id")?,
        dispatch_attempt: row.try_get("dispatch_attempt")?,
        conversation_id: row.try_get("conversation_id")?,
        machine_id,
        execution_id: row.try_get("execution_id")?,
        execution_generation: row.try_get("execution_generation")?,
        harness: harness.clone(),
        group: group.clone(),
        physical_account: physical_account.clone(),
        sent_model: row.try_get("sent_model")?,
        model_evidence: parse_evidence(&row.try_get::<String, _>("model_evidence")?)
            .ok_or_else(invalid_row)?,
        target,
        binding: BindingIdentity {
            owner_id,
            machine_id,
            harness,
            group,
            physical_account,
            generation: binding_generation,
            override_revision,
        },
        config_generation: row.try_get("config_generation")?,
        episode_id: row.try_get("episode_id")?,
    })
}

async fn load_attempt_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
) -> Result<Option<DispatchAssignment>, sqlx::Error> {
    let row: Option<sqlx::postgres::PgRow> = sqlx::query(
        "select command_id, dispatch_attempt, owner_id, conversation_id, machine_id,
                execution_id, execution_generation, harness, group_kind, provider_group,
                physical_account, sent_model, model_evidence, binding_generation,
                override_revision, config_generation, target_kind, subscription, account,
                episode_id
           from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt=$2",
    )
    .bind(command_id)
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(assignment_from_row).transpose()
}

/// Заморозить назначение впервые выдаваемой команды и попытки. Повтор с тем же
/// содержимым возвращает сохранённую строку; другое содержимое той же попытки
/// отклоняется (неизменяемость). Вызывающий уже держит очередь и обновления
/// команды; помощник не берёт замков пар и не создаёт строки провайдеров.
pub async fn record_dispatch_assignment_in_tx(
    conn: &mut PgConnection,
    assignment: &DispatchAssignment,
) -> Result<AssignmentRecord, QuotaStoreError> {
    if assignment.command_id.is_nil() || assignment.dispatch_attempt <= 0 {
        return Err(QuotaStoreError::Invalid("invalid dispatch assignment"));
    }
    // Повтор точного исторического назначения не перепроверяет изменчивое
    // состояние: истёкший эпизод, новый байндинг/правило или новая попытка
    // команды не переписывают уже сохранённую строку и не мешают её чтению.
    if let Some(existing) = load_attempt_in_tx(
        &mut *conn,
        assignment.command_id,
        assignment.dispatch_attempt,
    )
    .await?
    {
        return if existing == *assignment {
            Ok(AssignmentRecord::Replayed(existing))
        } else {
            Err(QuotaStoreError::AssignmentConflict)
        };
    }
    if assignment.owner_id.is_nil()
        || assignment.conversation_id.is_nil()
        || assignment.machine_id.is_nil()
        || assignment.execution_id.is_nil()
        || assignment.execution_generation <= 0
        || assignment.sent_model.is_empty()
        || assignment.episode_id == Some(Uuid::nil())
    {
        return Err(QuotaStoreError::Invalid("invalid dispatch assignment"));
    }
    check_binding_shape(assignment.owner_id, &assignment.binding)?;
    if assignment.binding.machine_id != assignment.machine_id
        || assignment.binding.harness != assignment.harness
        || assignment.binding.group != assignment.group
        || assignment.binding.physical_account != assignment.physical_account
    {
        return Err(QuotaStoreError::Invalid(
            "binding does not match assignment",
        ));
    }
    assignment
        .target
        .validate()
        .map_err(|_| QuotaStoreError::Invalid("invalid effective target"))?;

    // Один когерентный снимок со стражем: новая запись судится по нему, а не по
    // набору независимых чтений READ COMMITTED. Замка владельца здесь не берём
    // (под очередью это был бы обратный порядок); при смене просто повторяем.
    let mut snapshot = None;
    for _ in 0..4 {
        if let Some(current) =
            crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, assignment.owner_id)
                .await?
        {
            snapshot = Some(current);
            break;
        }
    }
    let snapshot = snapshot.ok_or(QuotaStoreError::SnapshotChanged)?;
    if snapshot.config_generation != assignment.config_generation {
        return Err(QuotaStoreError::StaleConfig);
    }
    check_binding_in_snapshot(&snapshot, assignment.owner_id, &assignment.binding)?;
    if assignment.model_evidence == ModelEvidence::PendingListed
        && !snapshot
            .harness(assignment.machine_id, &assignment.harness)
            .is_some_and(|harness| harness.lists_model(&assignment.sent_model))
    {
        return Err(QuotaStoreError::Invalid(
            "pending dispatch model is not listed",
        ));
    }
    let resolved = crate::quota_identity::resolve(
        &snapshot,
        &ResolveQuery {
            owner_id: assignment.owner_id,
            machine_id: assignment.machine_id,
            harness: &assignment.harness,
            model: &assignment.sent_model,
            evidence: assignment.model_evidence,
        },
    );
    let Some(identity) = resolved.binding_identity() else {
        return Err(QuotaStoreError::Invalid("dispatch model is not resolved"));
    };
    if identity != &assignment.binding {
        return Err(QuotaStoreError::Invalid(
            "binding does not match the resolved identity",
        ));
    }
    match (&resolved, &assignment.target) {
        (QuotaIdentity::Subscription { pair, .. }, BindingTarget::Pair(target))
            if pair == target => {}
        (QuotaIdentity::Outside { .. }, BindingTarget::Outside) => {}
        _ => {
            return Err(QuotaStoreError::Invalid(
                "target does not match the resolved identity",
            ));
        }
    }
    if let Some(episode_id) = assignment.episode_id {
        let target_pair = match &assignment.target {
            BindingTarget::Pair(pair) => pair,
            BindingTarget::Outside => {
                return Err(QuotaStoreError::Invalid(
                    "outside dispatch cannot reference an episode",
                ));
            }
        };
        let Some(episode) = episode_in_tx(&mut *conn, assignment.owner_id, episode_id).await?
        else {
            return Err(QuotaStoreError::StaleEpisode);
        };
        if !episode.active
            || episode.closed_at.is_some()
            || &episode.pair != target_pair
            || episode.config_generation != snapshot.config_generation
        {
            return Err(QuotaStoreError::Invalid(
                "dispatch episode does not match the assignment",
            ));
        }
    }

    // Первый захват проверяется по самой строке команды и связанным очереди/вводу/
    // исполнению: подменённые клиентом номер попытки, held-команда, чужая метка
    // или несовпавшая модель не получают новую печать.
    let row: Option<sqlx::postgres::PgRow> = sqlx::query(
        "select c.kind, c.delivery_state, c.dispatch_attempt, c.dispatch_claimed_at,
                c.machine_id, c.conversation_id, c.execution_id, c.execution_generation,
                c.stored_at, c.completed_at, c.last_status, c.last_status_rank,
                c.payload->'settings'->>'model' as settings_model,
                conv.owner_id, conv.harness, conv.machine_id as conversation_machine,
                conv.model as conversation_model,
                i.id as input_id, i.state as input_state,
                i.conversation_id as input_conversation,
                q.run_slot, q.run_slot_input_id, q.run_slot_attempt,
                e.id as execution_row_id, e.generation as execution_row_generation,
                e.conversation_id as execution_conversation, e.state as execution_state
           from commands c
           join conversations conv on conv.id=c.conversation_id
           join queue_state q on q.conversation_id=c.conversation_id
           left join inputs i on i.command_id=c.id
           left join executions e on e.id=c.execution_id
          where c.id=$1",
    )
    .bind(assignment.command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(QuotaStoreError::NotFound);
    };
    let kind: String = row.try_get("kind")?;
    let delivery_state: String = row.try_get("delivery_state")?;
    let actual_attempt: i32 = row.try_get("dispatch_attempt")?;
    let claimed_at: Option<DateTime<Utc>> = row.try_get("dispatch_claimed_at")?;
    let command_machine: Uuid = row.try_get("machine_id")?;
    let command_conversation: Uuid = row.try_get("conversation_id")?;
    let command_execution: Option<Uuid> = row.try_get("execution_id")?;
    let command_generation: Option<i64> = row.try_get("execution_generation")?;
    let stored_at: Option<DateTime<Utc>> = row.try_get("stored_at")?;
    let completed_at: Option<DateTime<Utc>> = row.try_get("completed_at")?;
    let last_status: Option<String> = row.try_get("last_status")?;
    let last_status_rank: i32 = row.try_get("last_status_rank")?;
    let settings_model: Option<String> = row.try_get("settings_model")?;
    let (owner_id, harness): (Uuid, String) = (row.try_get("owner_id")?, row.try_get("harness")?);
    let conversation_machine: Uuid = row.try_get("conversation_machine")?;
    let conversation_model: String = row.try_get("conversation_model")?;
    let input_id: Option<Uuid> = row.try_get("input_id")?;
    let input_state: Option<String> = row.try_get("input_state")?;
    let input_conversation: Option<Uuid> = row.try_get("input_conversation")?;
    let run_slot: String = row.try_get("run_slot")?;
    let run_slot_input_id: Option<Uuid> = row.try_get("run_slot_input_id")?;
    let run_slot_attempt: Option<i32> = row.try_get("run_slot_attempt")?;
    let execution_row_id: Option<Uuid> = row.try_get("execution_row_id")?;
    let execution_row_generation: Option<i64> = row.try_get("execution_row_generation")?;
    let execution_conversation: Option<Uuid> = row.try_get("execution_conversation")?;
    let execution_state: Option<String> = row.try_get("execution_state")?;
    if kind != "deliver_input" {
        return Err(QuotaStoreError::NotFirstClaim(
            "not a deliver_input command",
        ));
    }
    if delivery_state != "pending" {
        return Err(QuotaStoreError::NotFirstClaim("command is not pending"));
    }
    if actual_attempt != assignment.dispatch_attempt {
        return Err(QuotaStoreError::NotFirstClaim("dispatch attempt mismatch"));
    }
    if claimed_at.is_some() {
        return Err(QuotaStoreError::NotFirstClaim("command already claimed"));
    }
    if command_machine != assignment.machine_id
        || conversation_machine != assignment.machine_id
        || command_conversation != assignment.conversation_id
        || owner_id != assignment.owner_id
        || harness != assignment.harness
    {
        return Err(QuotaStoreError::NotFirstClaim(
            "command owner, machine, conversation or harness mismatch",
        ));
    }
    if command_execution != Some(assignment.execution_id)
        || command_generation != Some(assignment.execution_generation)
        || execution_row_id != Some(assignment.execution_id)
        || execution_row_generation != Some(assignment.execution_generation)
        || execution_conversation != Some(assignment.conversation_id)
        || execution_state.as_deref() != Some("running")
    {
        return Err(QuotaStoreError::NotFirstClaim(
            "execution is not the matching live one",
        ));
    }
    let sent_model: String = settings_model
        .filter(|model| !model.is_empty())
        .unwrap_or(conversation_model);
    if sent_model != assignment.sent_model {
        return Err(QuotaStoreError::NotFirstClaim("sent model mismatch"));
    }
    if stored_at.is_some()
        || completed_at.is_some()
        || last_status.is_some()
        || last_status_rank != 0
    {
        return Err(QuotaStoreError::NotFirstClaim(
            "command has already progressed past first claim",
        ));
    }
    let Some(input_id) = input_id else {
        return Err(QuotaStoreError::NotFirstClaim("command has no input row"));
    };
    if input_state.as_deref() != Some("dispatched")
        || input_conversation != Some(assignment.conversation_id)
        || run_slot != "dispatching"
        || run_slot_input_id != Some(input_id)
        || run_slot_attempt != Some(assignment.dispatch_attempt)
    {
        return Err(QuotaStoreError::NotFirstClaim(
            "queue is not dispatching this input attempt",
        ));
    }

    let (target_kind, subscription, account) = match &assignment.target {
        BindingTarget::Pair(pair) => (
            "pair",
            Some(pair.subscription.as_str()),
            Some(pair.account.as_str()),
        ),
        BindingTarget::Outside => ("outside", None, None),
    };
    let inserted = sqlx::query(
        "insert into quota_dispatch_assignments
           (command_id, dispatch_attempt, owner_id, conversation_id, machine_id,
            execution_id, execution_generation, harness, group_kind, provider_group,
            physical_account, sent_model, model_evidence, binding_generation,
            override_revision, config_generation, target_kind, subscription, account,
            episode_id)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20)
         on conflict (command_id, dispatch_attempt) do nothing",
    )
    .bind(assignment.command_id)
    .bind(assignment.dispatch_attempt)
    .bind(assignment.owner_id)
    .bind(assignment.conversation_id)
    .bind(assignment.machine_id)
    .bind(assignment.execution_id)
    .bind(assignment.execution_generation)
    .bind(&assignment.harness)
    .bind(assignment.group.kind())
    .bind(assignment.group.value())
    .bind(&assignment.physical_account)
    .bind(&assignment.sent_model)
    .bind(evidence_storage(assignment.model_evidence))
    .bind(assignment.binding.generation)
    .bind(assignment.binding.override_revision)
    .bind(assignment.config_generation)
    .bind(target_kind)
    .bind(subscription)
    .bind(account)
    .bind(assignment.episode_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(AssignmentRecord::Created(assignment.clone()));
    }
    let existing = load_attempt_in_tx(
        &mut *conn,
        assignment.command_id,
        assignment.dispatch_attempt,
    )
    .await?
    .ok_or(QuotaStoreError::NotFound)?;
    if &existing == assignment {
        Ok(AssignmentRecord::Replayed(existing))
    } else {
        Err(QuotaStoreError::AssignmentConflict)
    }
}

fn check_binding_in_snapshot(
    snapshot: &crate::quota_identity::QuotaSnapshot,
    owner_id: Uuid,
    binding: &BindingIdentity,
) -> Result<(), QuotaStoreError> {
    check_binding_shape(owner_id, binding)?;
    let key = binding.key();
    let generation = snapshot.generations.get(&key).copied().unwrap_or(0);
    let override_revision = snapshot.overrides.get(&key).map(|rule| rule.revision);
    if generation != binding.generation || override_revision != binding.override_revision {
        return Err(QuotaStoreError::StaleBinding);
    }
    Ok(())
}

pub async fn dispatch_assignment_for_attempt_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
) -> Result<Option<DispatchAssignment>, sqlx::Error> {
    load_attempt_in_tx(conn, command_id, attempt).await
}

/// Доказанный непрерывный префикс попыток команды, которые еще не передавались
/// воркеру. `None` — команды нет.
pub async fn proven_unsent_through_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar("select proven_unsent_through from commands where id=$1")
        .bind(command_id)
        .fetch_optional(&mut *conn)
        .await
}

/// Отметить текущую попытку доказанно неотправленной до захвата: только если она
/// прямо продолжает уже доказанный префикс и захват не ставился.
pub async fn record_proven_unsent_attempt_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update commands set proven_unsent_through=$2
          where id=$1 and dispatch_attempt=$2 and dispatch_claimed_at is null
            and proven_unsent_through=$2-1",
    )
    .bind(command_id)
    .bind(attempt)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Поздний факт `LimitReached` несёт команду, но не попытку. Учитываются только
/// попытки после доказанного неотправленного префикса; единственная печать
/// однозначна лишь для единственной возможной попытки, иначе — `Ambiguous`.
pub async fn dispatch_assignment_for_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<CommandAssignment, sqlx::Error> {
    let command: Option<(i32, i32)> =
        sqlx::query_as("select dispatch_attempt, proven_unsent_through from commands where id=$1")
            .bind(command_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((current_attempt, proven_unsent_through)) = command else {
        return Ok(CommandAssignment::Missing);
    };
    let rows: Vec<sqlx::postgres::PgRow> = sqlx::query(
        "select command_id, dispatch_attempt, owner_id, conversation_id, machine_id,
                execution_id, execution_generation, harness, group_kind, provider_group,
                physical_account, sent_model, model_evidence, binding_generation,
                override_revision, config_generation, target_kind, subscription, account,
                episode_id
           from quota_dispatch_assignments
          where command_id=$1 and dispatch_attempt>$2
          order by dispatch_attempt limit 2",
    )
    .bind(command_id)
    .bind(proven_unsent_through)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(CommandAssignment::Missing);
    }
    if rows.len() > 1 {
        return Ok(CommandAssignment::Ambiguous);
    }
    let assignment = assignment_from_row(&rows[0])?;
    if assignment.dispatch_attempt == current_attempt
        && current_attempt - proven_unsent_through == 1
    {
        Ok(CommandAssignment::Unique(Box::new(assignment)))
    } else {
        Ok(CommandAssignment::Ambiguous)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaEpisode {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub pair: QuotaPair,
    pub kind: EpisodeKind,
    pub window: Window,
    pub resets_at: Option<DateTime<Utc>>,
    pub config_generation: i64,
    pub active: bool,
    pub opened_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

fn episode_from_row(row: &sqlx::postgres::PgRow) -> Result<QuotaEpisode, sqlx::Error> {
    let subscription: String = row.try_get("subscription")?;
    let account: String = row.try_get("account")?;
    let pair = QuotaPair::new(subscription, account).map_err(|_| invalid_row())?;
    let kind = parse_episode_kind(&row.try_get::<String, _>("kind")?).ok_or_else(invalid_row)?;
    let window = parse_window(&row.try_get::<String, _>("window_kind")?).ok_or_else(invalid_row)?;
    let state: String = row.try_get("state")?;
    Ok(QuotaEpisode {
        id: row.try_get("id")?,
        owner_id: row.try_get("owner_id")?,
        pair,
        kind,
        window,
        resets_at: row.try_get("resets_at")?,
        config_generation: row.try_get("config_generation")?,
        active: state == "active",
        opened_at: row.try_get("opened_at")?,
        closed_at: row.try_get("closed_at")?,
    })
}

pub async fn episode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    episode_id: Uuid,
) -> Result<Option<QuotaEpisode>, sqlx::Error> {
    let row: Option<sqlx::postgres::PgRow> = sqlx::query(
        "select id, owner_id, subscription, account, kind, window_kind, resets_at,
                config_generation, state, opened_at, closed_at
           from quota_episodes where id=$1 and owner_id=$2",
    )
    .bind(episode_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(episode_from_row).transpose()
}

/// Открыть эпизод или вернуть действующий. Новый id появляется при смене
/// `resets_at` (новое окно или новая метка окна), смене поколения правил или
/// закрытии; один лишь срок сброса не пересоздаёт эпизод, чтобы пробуждение
/// после сброса и его повторы до нового окна оставались привязаны к тому же
/// эпизоду. Вызывающий уже взял замки пары и очереди, если помощник вызывается
/// под очередью.
#[allow(clippy::too_many_arguments)]
pub async fn ensure_active_episode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    kind: EpisodeKind,
    window: Window,
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<QuotaEpisode, QuotaStoreError> {
    validate_pair_window(pair, window)?;
    if kind == EpisodeKind::WeeklyReserve && window != Window::Weekly {
        return Err(QuotaStoreError::Invalid(
            "weekly reserve requires the weekly window",
        ));
    }
    let now = micros(now);
    let resets_at = resets_at.map(micros);
    let config_generation = owner_config_generation_in_tx(&mut *conn, owner_id).await?;
    // Держим запрет на смену неключевого состояния эпизода, но не блокируем FK
    // KEY SHARE ссылок на него из-под очереди разговора: иначе смена настроек,
    // держащая очередь, и SJ/правило, держащие эпизод, образуют цикл замков.
    let active: Option<(Uuid, Option<DateTime<Utc>>, i64)> = sqlx::query_as(
        "select id, resets_at, config_generation
           from quota_episodes
          where owner_id=$1 and subscription=$2 and account=$3
            and kind=$4 and window_kind=$5 and state='active'
          for no key update",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .bind(kind.as_str())
    .bind(window.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((id, stored_resets, stored_generation)) = &active
        && *stored_resets == resets_at
        && *stored_generation == config_generation
    {
        return episode_in_tx(&mut *conn, owner_id, *id)
            .await?
            .ok_or(QuotaStoreError::Invalid("active episode disappeared"));
    }
    if let Some((old_id, _, _)) = active {
        sqlx::query("update quota_episodes set state='closed', closed_at=$2 where id=$1")
            .bind(old_id)
            .bind(now)
            .execute(&mut *conn)
            .await?;
    }
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into quota_episodes
           (id, owner_id, subscription, account, kind, window_kind, resets_at,
            config_generation, state, opened_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,'active',$9)",
    )
    .bind(id)
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .bind(kind.as_str())
    .bind(window.as_str())
    .bind(resets_at)
    .bind(config_generation)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(QuotaEpisode {
        id,
        owner_id,
        pair: pair.clone(),
        kind,
        window,
        resets_at,
        config_generation,
        active: true,
        opened_at: now,
        closed_at: None,
    })
}

pub async fn close_active_episode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    kind: EpisodeKind,
    window: Window,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let changed = sqlx::query(
        "update quota_episodes set state='closed', closed_at=$6
          where owner_id=$1 and subscription=$2 and account=$3
            and kind=$4 and window_kind=$5 and state='active'",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .bind(kind.as_str())
    .bind(window.as_str())
    .bind(micros(now))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(changed > 0)
}

/// Эпизод всё ещё текущий по идентичности: активен, не закрыт, совпадает с
/// парой/видом/окном и текущим поколением правил. Срок сброса здесь не
/// проверяется: после `resets_at` эпизод ещё нужен сверке сброса, поздним
/// повторам и разбору старых фактов; новое окно закрывает его отдельно.
#[allow(clippy::too_many_arguments)]
pub async fn validate_current_episode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    episode_id: Uuid,
    pair: &QuotaPair,
    kind: EpisodeKind,
    window: Window,
) -> Result<QuotaEpisode, QuotaStoreError> {
    let Some(episode) = episode_in_tx(&mut *conn, owner_id, episode_id).await? else {
        return Err(QuotaStoreError::StaleEpisode);
    };
    if !episode.active
        || episode.closed_at.is_some()
        || &episode.pair != pair
        || episode.kind != kind
        || episode.window != window
    {
        return Err(QuotaStoreError::StaleEpisode);
    }
    let config_generation = owner_config_generation_in_tx(&mut *conn, owner_id).await?;
    if episode.config_generation != config_generation {
        return Err(QuotaStoreError::StaleEpisode);
    }
    Ok(episode)
}

/// Текущий эпизод, в пределах которого ещё можно тратить резерв: тот же
/// текущий эпизод и срок сброса не прошедший. Устаревший по времени эпизод
/// запрещает новое разрешение и трату, но не мешает сверке сброса и replay
/// исторического назначения.
#[allow(clippy::too_many_arguments)]
pub async fn validate_spendable_episode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    episode_id: Uuid,
    pair: &QuotaPair,
    kind: EpisodeKind,
    window: Window,
    now: DateTime<Utc>,
) -> Result<QuotaEpisode, QuotaStoreError> {
    let episode =
        validate_current_episode_in_tx(&mut *conn, owner_id, episode_id, pair, kind, window)
            .await?;
    if episode.resets_at.is_some_and(|at| at <= micros(now)) {
        return Err(QuotaStoreError::StaleEpisode);
    }
    Ok(episode)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReserveGrant {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub pair: QuotaPair,
    pub window: Window,
    pub episode_id: Uuid,
    pub binding: BindingIdentity,
    pub config_generation: i64,
    pub conversation_generation: i64,
    pub hold_generation: i64,
    pub granted_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub revoked_reason: Option<String>,
}

pub struct ReserveGrantRequest<'a> {
    pub conversation_id: Uuid,
    pub pair: &'a QuotaPair,
    pub episode_id: Uuid,
    pub binding: &'a BindingIdentity,
    pub expires_at: Option<DateTime<Utc>>,
    pub now: DateTime<Utc>,
}

fn reserve_grant_from_row(row: &sqlx::postgres::PgRow) -> Result<ReserveGrant, sqlx::Error> {
    let subscription: String = row.try_get("subscription")?;
    let account: String = row.try_get("account")?;
    let pair = QuotaPair::new(subscription, account).map_err(|_| invalid_row())?;
    let window = parse_window(&row.try_get::<String, _>("window_kind")?).ok_or_else(invalid_row)?;
    let machine_id: Uuid = row.try_get("binding_machine_id")?;
    let harness: String = row.try_get("binding_harness")?;
    let group_kind: String = row.try_get("binding_group_kind")?;
    let provider_group: String = row.try_get("binding_provider_group")?;
    let group = ProviderGroup::parse(&group_kind, &provider_group).ok_or_else(invalid_row)?;
    let owner_id: Uuid = row.try_get("owner_id")?;
    Ok(ReserveGrant {
        id: row.try_get("id")?,
        owner_id,
        conversation_id: row.try_get("conversation_id")?,
        pair,
        window,
        episode_id: row.try_get("episode_id")?,
        binding: BindingIdentity {
            owner_id,
            machine_id,
            harness,
            group,
            physical_account: row.try_get("binding_physical_account")?,
            generation: row.try_get("binding_generation")?,
            override_revision: row.try_get("override_revision")?,
        },
        config_generation: row.try_get("config_generation")?,
        conversation_generation: row.try_get("conversation_generation")?,
        hold_generation: row.try_get("hold_generation")?,
        granted_at: row.try_get("granted_at")?,
        expires_at: row.try_get("expires_at")?,
        revoked_at: row.try_get("revoked_at")?,
        revoked_reason: row.try_get("revoked_reason")?,
    })
}

/// Выдать разрешение тратить недельный резерв только на предъявленный
/// действующий эпизод и текущую привязку разговора. Прежнее активное
/// разрешение той же тройки отзывается. Вызывающий уже держит очередь
/// разговора и заранее взял строку пары; помощник не ждёт выполняемое задание.
pub async fn grant_reserve_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    request: &ReserveGrantRequest<'_>,
) -> Result<ReserveGrant, QuotaStoreError> {
    validate_pair_window(request.pair, Window::Weekly)?;
    let now = micros(request.now);
    let owns: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1 and owner_id=$2)",
    )
    .bind(request.conversation_id)
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await?;
    if !owns {
        return Err(QuotaStoreError::NotFound);
    }
    check_binding_current_in_tx(&mut *conn, owner_id, request.binding).await?;
    let episode = validate_spendable_episode_in_tx(
        &mut *conn,
        owner_id,
        request.episode_id,
        request.pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        now,
    )
    .await?;
    sqlx::query(
        "update quota_reserve_grants
            set revoked_at=$3, revoked_reason='replaced'
          where owner_id=$1 and conversation_id=$2 and revoked_at is null
            and subscription=$4 and account=$5 and window_kind='weekly'",
    )
    .bind(owner_id)
    .bind(request.conversation_id)
    .bind(now)
    .bind(&request.pair.subscription)
    .bind(&request.pair.account)
    .execute(&mut *conn)
    .await?;
    let id = Uuid::now_v7();
    let (conversation_generation, hold_generation) = current_hold_generation_in_tx(
        &mut *conn,
        owner_id,
        request.conversation_id,
        &weekly_reason_key(&request.pair.subscription, &request.pair.account),
    )
    .await?;
    sqlx::query(
        "insert into quota_reserve_grants
           (id, owner_id, conversation_id, subscription, account, window_kind,
            episode_id, binding_machine_id, binding_harness, binding_group_kind,
            binding_provider_group, binding_physical_account, binding_generation,
            override_revision, config_generation, conversation_generation,
            hold_generation, granted_at, expires_at)
         values($1,$2,$3,$4,$5,'weekly',$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)",
    )
    .bind(id)
    .bind(owner_id)
    .bind(request.conversation_id)
    .bind(&request.pair.subscription)
    .bind(&request.pair.account)
    .bind(request.episode_id)
    .bind(request.binding.machine_id)
    .bind(&request.binding.harness)
    .bind(request.binding.group.kind())
    .bind(request.binding.group.value())
    .bind(&request.binding.physical_account)
    .bind(request.binding.generation)
    .bind(request.binding.override_revision)
    .bind(episode.config_generation)
    .bind(conversation_generation)
    .bind(hold_generation)
    .bind(now)
    .bind(request.expires_at.map(micros))
    .execute(&mut *conn)
    .await?;
    Ok(ReserveGrant {
        id,
        owner_id,
        conversation_id: request.conversation_id,
        pair: request.pair.clone(),
        window: Window::Weekly,
        episode_id: request.episode_id,
        binding: request.binding.clone(),
        config_generation: episode.config_generation,
        conversation_generation,
        hold_generation,
        granted_at: now,
        expires_at: request.expires_at.map(micros),
        revoked_at: None,
        revoked_reason: None,
    })
}

pub async fn revoke_reserve_grants_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "update quota_reserve_grants set revoked_at=$3, revoked_reason=$4
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(micros(now))
    .bind(reason)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// Отозвать активные разрешения только этой пары и разговора: ручной расход
/// резерва одной подписки не должен затрагивать соседнюю пару или её разрешение.
pub async fn revoke_reserve_grants_for_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    pair: &QuotaPair,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "update quota_reserve_grants
            set revoked_at=$4, revoked_reason=$5
          where owner_id=$1 and conversation_id=$2 and revoked_at is null
            and subscription=$3 and account=$6 and window_kind='weekly'",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(&pair.subscription)
    .bind(micros(now))
    .bind(reason)
    .bind(&pair.account)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantValidation {
    Active(ReserveGrant),
    Stale {
        grant: Option<ReserveGrant>,
        reason: &'static str,
    },
    Missing,
}

/// Проверить активное разрешение резерва по действующему эпизоду, привязке и
/// поколению правил. Время само по себе разрешением не является: устаревший
/// эпизод, привязка или поколение отклоняют даже неистёкший срок.
pub async fn validate_reserve_grant_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    pair: &QuotaPair,
    expected_binding: &BindingIdentity,
    now: DateTime<Utc>,
) -> Result<GrantValidation, sqlx::Error> {
    let now = micros(now);
    let row: Option<sqlx::postgres::PgRow> = sqlx::query(
        "select * from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and subscription=$3 and account=$4
            and window_kind='weekly' and revoked_at is null
          order by granted_at desc limit 1",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(GrantValidation::Missing);
    };
    let grant = reserve_grant_from_row(&row)?;
    if grant.expires_at.is_some_and(|at| at <= now) {
        return Ok(GrantValidation::Stale {
            grant: Some(grant),
            reason: "expired",
        });
    }
    if &grant.binding != expected_binding {
        return Ok(GrantValidation::Stale {
            grant: Some(grant),
            reason: "binding",
        });
    }
    match check_binding_current_in_tx(&mut *conn, owner_id, expected_binding).await {
        Ok(()) => {}
        Err(QuotaStoreError::Db(error)) => return Err(error),
        Err(_) => {
            return Ok(GrantValidation::Stale {
                grant: Some(grant),
                reason: "binding",
            });
        }
    }
    let config_generation = owner_config_generation_in_tx(&mut *conn, owner_id).await?;
    if grant.config_generation != config_generation {
        return Ok(GrantValidation::Stale {
            grant: Some(grant),
            reason: "config",
        });
    }
    let (conversation_generation, hold_generation) = current_hold_generation_in_tx(
        &mut *conn,
        owner_id,
        conversation_id,
        &weekly_reason_key(&pair.subscription, &pair.account),
    )
    .await?;
    if grant.conversation_generation != conversation_generation {
        return Ok(GrantValidation::Stale {
            grant: Some(grant),
            reason: "conversation",
        });
    }
    if grant.hold_generation != hold_generation {
        return Ok(GrantValidation::Stale {
            grant: Some(grant),
            reason: "hold",
        });
    }
    let episode = match validate_spendable_episode_in_tx(
        &mut *conn,
        owner_id,
        grant.episode_id,
        &grant.pair,
        EpisodeKind::WeeklyReserve,
        Window::Weekly,
        now,
    )
    .await
    {
        Ok(episode) => episode,
        Err(QuotaStoreError::Db(error)) => return Err(error),
        Err(_) => {
            return Ok(GrantValidation::Stale {
                grant: Some(grant),
                reason: "episode",
            });
        }
    };
    // Сверка с авторитетным окном пары без ротации общего эпизода: чтение не
    // двигает окно, но уже наблюдённый новый сброс не пропускает старую выдачу до
    // задания правила. Небольшая поправка срока остаётся тем же окном.
    let row_exists: bool = sqlx::query_scalar(
        "select exists(select 1 from provider_limits where provider=$1 and account=$2)",
    )
    .bind(&grant.pair.subscription)
    .bind(&grant.pair.account)
    .fetch_one(&mut *conn)
    .await?;
    if row_exists {
        let (active, authoritative) =
            crate::crunch::reserve_active_reset_in_tx(&mut *conn, &grant.pair).await?;
        if !active || authoritative.map(micros) != episode.resets_at {
            return Ok(GrantValidation::Stale {
                grant: Some(grant),
                reason: "episode",
            });
        }
    }
    Ok(GrantValidation::Active(grant))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeRecheck {
    pub job_id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub pair: QuotaPair,
    pub episode_kind: EpisodeKind,
    pub window: Window,
    pub episode_id: Uuid,
    pub binding: BindingIdentity,
    pub config_generation: i64,
}

pub struct WakeRecheckRequest<'a> {
    pub job_id: Uuid,
    pub conversation_id: Uuid,
    pub pair: &'a QuotaPair,
    pub episode_kind: EpisodeKind,
    pub window: Window,
    pub episode_id: Uuid,
    pub binding: &'a BindingIdentity,
    pub now: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeRecheckRecord {
    Created(WakeRecheck),
    Replayed(WakeRecheck),
}

fn wake_recheck_from_row(row: &sqlx::postgres::PgRow) -> Result<WakeRecheck, sqlx::Error> {
    let subscription: String = row.try_get("subscription")?;
    let account: String = row.try_get("account")?;
    let pair = QuotaPair::new(subscription, account).map_err(|_| invalid_row())?;
    let episode_kind =
        parse_episode_kind(&row.try_get::<String, _>("episode_kind")?).ok_or_else(invalid_row)?;
    let window = parse_window(&row.try_get::<String, _>("window_kind")?).ok_or_else(invalid_row)?;
    let machine_id: Uuid = row.try_get("binding_machine_id")?;
    let harness: String = row.try_get("binding_harness")?;
    let group_kind: String = row.try_get("binding_group_kind")?;
    let provider_group: String = row.try_get("binding_provider_group")?;
    let group = ProviderGroup::parse(&group_kind, &provider_group).ok_or_else(invalid_row)?;
    let owner_id: Uuid = row.try_get("owner_id")?;
    Ok(WakeRecheck {
        job_id: row.try_get("job_id")?,
        owner_id,
        conversation_id: row.try_get("conversation_id")?,
        pair,
        episode_kind,
        window,
        episode_id: row.try_get("episode_id")?,
        binding: BindingIdentity {
            owner_id,
            machine_id,
            harness,
            group,
            physical_account: row.try_get("binding_physical_account")?,
            generation: row.try_get("binding_generation")?,
            override_revision: row.try_get("override_revision")?,
        },
        config_generation: row.try_get("config_generation")?,
    })
}

pub async fn wake_recheck_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
) -> Result<Option<WakeRecheck>, sqlx::Error> {
    let row: Option<sqlx::postgres::PgRow> =
        sqlx::query("select * from quota_wake_rechecks where job_id=$1")
            .bind(job_id)
            .fetch_optional(&mut *conn)
            .await?;
    row.as_ref().map(wake_recheck_from_row).transpose()
}

/// Привязать задание пробуждения к эпизоду и привязке. Вызывающий уже держит
/// замок задания и очереди; помощник не переписывает старые задания без строки.
pub async fn record_wake_recheck_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    request: &WakeRecheckRequest<'_>,
) -> Result<WakeRecheckRecord, QuotaStoreError> {
    validate_pair_window(request.pair, request.window)?;
    if request.episode_kind == EpisodeKind::WeeklyReserve && request.window != Window::Weekly {
        return Err(QuotaStoreError::Invalid(
            "weekly reserve requires the weekly window",
        ));
    }
    let now = micros(request.now);
    let job: Option<(Uuid, Uuid, String)> =
        sqlx::query_as("select owner_id, conversation_id, kind from scheduled_jobs where id=$1")
            .bind(request.job_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((job_owner, conversation_id, kind)) = job else {
        return Err(QuotaStoreError::NotFound);
    };
    if job_owner != owner_id || conversation_id != request.conversation_id || kind != "wake" {
        return Err(QuotaStoreError::Invalid(
            "wake recheck does not match the scheduled wake",
        ));
    }
    check_binding_current_in_tx(&mut *conn, owner_id, request.binding).await?;
    let episode = validate_current_episode_in_tx(
        &mut *conn,
        owner_id,
        request.episode_id,
        request.pair,
        request.episode_kind,
        request.window,
    )
    .await?;
    let recheck = WakeRecheck {
        job_id: request.job_id,
        owner_id,
        conversation_id: request.conversation_id,
        pair: request.pair.clone(),
        episode_kind: request.episode_kind,
        window: request.window,
        episode_id: request.episode_id,
        binding: request.binding.clone(),
        config_generation: episode.config_generation,
    };
    let inserted = sqlx::query(
        "insert into quota_wake_rechecks
           (job_id, owner_id, conversation_id, subscription, account, episode_kind,
            window_kind, episode_id, binding_machine_id, binding_harness,
            binding_group_kind, binding_provider_group, binding_physical_account,
            binding_generation, override_revision, config_generation, created_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)
         on conflict (job_id) do nothing",
    )
    .bind(request.job_id)
    .bind(owner_id)
    .bind(request.conversation_id)
    .bind(&request.pair.subscription)
    .bind(&request.pair.account)
    .bind(request.episode_kind.as_str())
    .bind(request.window.as_str())
    .bind(request.episode_id)
    .bind(request.binding.machine_id)
    .bind(&request.binding.harness)
    .bind(request.binding.group.kind())
    .bind(request.binding.group.value())
    .bind(&request.binding.physical_account)
    .bind(request.binding.generation)
    .bind(request.binding.override_revision)
    .bind(episode.config_generation)
    .bind(now)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(WakeRecheckRecord::Created(recheck));
    }
    let existing = wake_recheck_in_tx(&mut *conn, request.job_id)
        .await?
        .ok_or(QuotaStoreError::NotFound)?;
    if existing == recheck {
        Ok(WakeRecheckRecord::Replayed(existing))
    } else {
        Err(QuotaStoreError::WakeConflict)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeCheck {
    Current(WakeRecheck),
    Stale {
        recheck: Option<WakeRecheck>,
        reason: &'static str,
    },
    Missing,
}

/// Проверить задание пробуждения после замков: эпизод, привязка и поколение
/// правил обязаны совпасть. Срок сброса здесь не отсекает задание: штатное
/// пробуждение приходит на `wake_at + reset_grace`, повторяет проверку сброса
/// позже и не означает разрешения тратить резерв. Закрытый, заменённый,
/// пересозданный или перепривязанный (включая A→B→A) эпизод отклоняется, как и
/// устаревшая привязка/правила; задание без строки — старое, его разбирает
/// прежний путь.
pub async fn validate_wake_recheck_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    job_id: Uuid,
    expected_binding: &BindingIdentity,
) -> Result<WakeCheck, sqlx::Error> {
    let Some(recheck) = wake_recheck_in_tx(&mut *conn, job_id).await? else {
        return Ok(WakeCheck::Missing);
    };
    if recheck.owner_id != owner_id {
        return Ok(WakeCheck::Missing);
    }
    if let Some(epoch) = wake_epoch_in_tx(&mut *conn, job_id).await? {
        let current = wake_epoch_matches_current_in_tx(
            &mut *conn,
            owner_id,
            recheck.conversation_id,
            job_id,
            &epoch.reason_key,
        )
        .await?;
        if current != WakeEpochCheck::Current {
            return Ok(WakeCheck::Stale {
                recheck: Some(recheck),
                reason: "epoch",
            });
        }
    }
    if &recheck.binding != expected_binding {
        return Ok(WakeCheck::Stale {
            recheck: Some(recheck),
            reason: "binding",
        });
    }
    match check_binding_current_in_tx(&mut *conn, owner_id, expected_binding).await {
        Ok(()) => {}
        Err(QuotaStoreError::Db(error)) => return Err(error),
        Err(_) => {
            return Ok(WakeCheck::Stale {
                recheck: Some(recheck),
                reason: "binding",
            });
        }
    }
    let config_generation = owner_config_generation_in_tx(&mut *conn, owner_id).await?;
    if recheck.config_generation != config_generation {
        return Ok(WakeCheck::Stale {
            recheck: Some(recheck),
            reason: "config",
        });
    }
    match validate_current_episode_in_tx(
        &mut *conn,
        owner_id,
        recheck.episode_id,
        &recheck.pair,
        recheck.episode_kind,
        recheck.window,
    )
    .await
    {
        Ok(_) => Ok(WakeCheck::Current(recheck)),
        Err(QuotaStoreError::Db(error)) => Err(error),
        Err(_) => Ok(WakeCheck::Stale {
            recheck: Some(recheck),
            reason: "episode",
        }),
    }
}

/// Проверить, что ключ ещё есть в снимке: используется показом владельцу и
/// тестами пересоздания строк каталога без потери правила.
pub fn override_key_present(
    snapshot: &crate::quota_identity::QuotaSnapshot,
    key: &BindingKey,
) -> bool {
    key_present(snapshot, key)
}
