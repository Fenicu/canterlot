//! Жизненный цикл пары OpenCode Go: режим источника, подтверждённый перевод
//! старого входа, перенос бесплатного запрета, проверка сброса после реального
//! отказа и явные факты допуска/запаса для выбора аккаунта.
//!
//! Все функции работают в транзакции вызывающего. Старые пары и `owner` без
//! явной строки режима остаются на прежнем канале; прямые снимки 0202 не
//! дублируются здесь второй таблицей привязок.

use std::time::Duration as StdDuration;

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, Duration, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::free_tier;
use crate::go_usage::{self, WindowStatus};
use crate::limits::Window;
use crate::quota_identity::QuotaPair;
use crate::session_tools::go_selection;

pub const GO_SUBSCRIPTION: &str = "opencode";

#[derive(Debug, thiserror::Error)]
pub enum QuotaLifecycleError {
    #[error("invalid quota lifecycle request: {0}")]
    Invalid(&'static str),
    #[error("quota pair conversion conflict: {0}")]
    Conflict(&'static str),
    #[error("named pair has no successful direct poll snapshot")]
    NoSuccessfulPoll,
    #[error("legacy free block mapping is ambiguous")]
    AmbiguousLegacyFree,
    #[error("direct poll snapshot is not current: {0}")]
    SnapshotRejected(&'static str),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Режим источника пары. Отсутствие строки жизненного цикла — прежний канал.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairSourceMode {
    Legacy,
    Named,
}

impl PairSourceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Named => "named",
        }
    }
}

/// Режим источника под замком пары (или по чтению в транзакции вызывающего).
pub async fn pair_source_mode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<PairSourceMode, sqlx::Error> {
    if owner_id.is_nil() || provider != GO_SUBSCRIPTION || !valid_account(account) {
        return Ok(PairSourceMode::Legacy);
    }
    let mode: Option<String> = sqlx::query_scalar(
        "select mode from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match mode.as_deref() {
        Some("named") => PairSourceMode::Named,
        _ => PairSourceMode::Legacy,
    })
}

pub async fn is_named_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<bool, sqlx::Error> {
    Ok(pair_source_mode_in_tx(conn, owner_id, provider, account).await? == PairSourceMode::Named)
}

/// Явная старая область, которую владелец подтвердил как ту же реальную
/// подписку. Без неё бесплатный запрет не угадывается.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyFreeScope {
    pub machine_id: Uuid,
    pub harness: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversionConfirmation {
    pub confirmation_id: Uuid,
    pub polling_machine_id: Uuid,
    pub legacy_scopes: Vec<LegacyFreeScope>,
}

/// Явное подтверждение новой именованной пары, не связанной со старым входом.
/// Она не занимает старую область и не переносит её бесплатный запрет.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreshPairConfirmation {
    pub confirmation_id: Uuid,
    pub polling_machine_id: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionOutcome {
    Confirmed { copied_free_blocks: usize },
    Replayed,
}

/// Подтверждённый перевод старой подписки в именованную пару. Выполняется одной
/// транзакцией только после первого успешного прямого опроса: режим меняется
/// атомарно, старые области закрепляются за парой, активный legacy-запрет
/// копируется в её учётную запись. Другие пары, старые удержания и очереди не
/// переписываются.
/// Причина, по которой последний успешный прямой снимок нельзя считать текущим.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotReject {
    Missing,
    SourceMissing,
    SourceMismatch,
    NotLatestSuccess,
    SupersedingFailure,
    FutureTimestamp,
    StaleAge,
    WindowNotOk,
    WindowExpired,
}

impl SnapshotReject {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "snapshot_missing",
            Self::SourceMissing => "source_missing",
            Self::SourceMismatch => "snapshot_source_mismatch",
            Self::NotLatestSuccess => "snapshot_not_latest_success",
            Self::SupersedingFailure => "snapshot_superseded_by_failure",
            Self::FutureTimestamp => "snapshot_future",
            Self::StaleAge => "snapshot_stale",
            Self::WindowNotOk => "snapshot_window_not_ok",
            Self::WindowExpired => "snapshot_window_expired",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CurrentGoSnapshot {
    pub snapshot: go_usage::PublishedSnapshot,
    pub state: go_usage::PollState,
}

/// Единая строгая проверка текущего успешного снимка Go для перехода,
/// допуска платного выбора и настоящего пробуждения после отказа. Снимок
/// обязан быть последним успехом текущего источника по паре, не перекрыт
/// последующей ошибкой, не старше допустимого возраста, а все три окна —
/// `ok` ниже предела с ещё не наступившим сроком сброса. Ожидающий опрос
/// (`pending_refresh`) не является ошибкой.
pub(crate) async fn current_go_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
    max_age: StdDuration,
) -> Result<Result<CurrentGoSnapshot, SnapshotReject>, sqlx::Error> {
    if owner_id.is_nil() || !valid_account(account) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid current snapshot pair".into(),
        ));
    }
    let Some(state) = go_usage::load_poll_state_in_tx(&mut *conn, owner_id, account).await? else {
        return Ok(Err(SnapshotReject::Missing));
    };
    let Some(source) = state.source else {
        return Ok(Err(SnapshotReject::SourceMissing));
    };
    let Some(snapshot) =
        go_usage::load_latest_snapshot_in_tx(&mut *conn, owner_id, account).await?
    else {
        return Ok(Err(SnapshotReject::Missing));
    };
    if snapshot.machine_id != source.machine_id
        || snapshot.profile_id != source.profile_id
        || snapshot.binding_revision != source.binding_revision
    {
        return Ok(Err(SnapshotReject::SourceMismatch));
    }
    if state.last_success_attempt != Some(snapshot.attempt)
        || snapshot.attempt == 0
        || snapshot.attempt > state.latest_attempt
    {
        return Ok(Err(SnapshotReject::NotLatestSuccess));
    }
    if state
        .last_failure
        .as_ref()
        .is_some_and(|failure| failure.attempt >= snapshot.attempt)
    {
        return Ok(Err(SnapshotReject::SupersedingFailure));
    }
    if snapshot.hub_started_at > now || snapshot.hub_received_at > now {
        return Ok(Err(SnapshotReject::FutureTimestamp));
    }
    let age = now.signed_duration_since(snapshot.hub_started_at);
    if age < Duration::zero() {
        return Ok(Err(SnapshotReject::FutureTimestamp));
    }
    match age.to_std() {
        Ok(age) if age <= max_age => {}
        _ => return Ok(Err(SnapshotReject::StaleAge)),
    }
    for window in [&snapshot.rolling, &snapshot.weekly, &snapshot.monthly] {
        if window.status != WindowStatus::Ok || window.percent >= 100 {
            return Ok(Err(SnapshotReject::WindowNotOk));
        }
        if window.resets_at <= now {
            return Ok(Err(SnapshotReject::WindowExpired));
        }
    }
    Ok(Ok(CurrentGoSnapshot { snapshot, state }))
}

async fn refresh_projection_from_snapshot_in_tx(
    conn: &mut PgConnection,
    account: &str,
    snapshot: &go_usage::PublishedSnapshot,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update provider_limits
            set five_hour_used_permille=$3, five_hour_resets_at=$4,
                five_hour_observed_at=$5, weekly_used_permille=$6,
                weekly_resets_at=$7, weekly_observed_at=$8,
                monthly_used_permille=$9, monthly_resets_at=$10,
                monthly_observed_at=$11, five_hour_absent_at=null,
                data_confidence='exact', updated_at=$12
          where provider=$1 and account=$2",
    )
    .bind(GO_SUBSCRIPTION)
    .bind(account)
    .bind(i32::from(snapshot.rolling.percent) * 10)
    .bind(snapshot.rolling.resets_at)
    .bind(snapshot.worker_fetched_at)
    .bind(i32::from(snapshot.weekly.percent) * 10)
    .bind(snapshot.weekly.resets_at)
    .bind(snapshot.worker_fetched_at)
    .bind(i32::from(snapshot.monthly.percent) * 10)
    .bind(snapshot.monthly.resets_at)
    .bind(snapshot.worker_fetched_at)
    .bind(snapshot.hub_received_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn confirm_legacy_pair_conversion_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    confirmation: &ConversionConfirmation,
    now: DateTime<Utc>,
) -> Result<ConversionOutcome, QuotaLifecycleError> {
    if owner_id.is_nil()
        || pair.subscription != GO_SUBSCRIPTION
        || pair.validate().is_err()
        || confirmation.confirmation_id.is_nil()
        || confirmation.polling_machine_id.is_nil()
        || confirmation.legacy_scopes.is_empty()
    {
        return Err(QuotaLifecycleError::Invalid(
            "invalid pair conversion request",
        ));
    }
    let polling_owner: Option<Uuid> =
        sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(confirmation.polling_machine_id)
            .fetch_optional(&mut *conn)
            .await?;
    if polling_owner != Some(owner_id) {
        return Err(QuotaLifecycleError::Invalid("polling machine is not owned"));
    }
    let mut scopes = confirmation.legacy_scopes.clone();
    scopes.sort_by(|left, right| {
        (left.machine_id, left.harness.as_str()).cmp(&(right.machine_id, right.harness.as_str()))
    });
    scopes.dedup();
    for scope in &scopes {
        if scope.machine_id.is_nil() || !crate::quota_identity::valid_harness(&scope.harness) {
            return Err(QuotaLifecycleError::Invalid("invalid legacy scope"));
        }
        let owner: Option<Uuid> = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(scope.machine_id)
            .fetch_optional(&mut *conn)
            .await?;
        if owner != Some(owner_id) {
            return Err(QuotaLifecycleError::Invalid(
                "legacy scope machine is not owned",
            ));
        }
    }
    go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &pair.account).await?;
    let existing = sqlx::query_as::<_, (String, Option<Uuid>, String, Option<Uuid>)>(
        "select mode, confirmation_id, origin, polling_machine_id
           from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((mode, confirmation_id, origin, polling_machine_id)) = &existing {
        if mode == "named"
            && *confirmation_id == Some(confirmation.confirmation_id)
            && origin == "converted"
            && *polling_machine_id == Some(confirmation.polling_machine_id)
        {
            let mapped: Vec<(Uuid, String)> = sqlx::query_as(
                "select machine_id, harness from quota_pair_legacy_scopes
                  where owner_id=$1 and provider=$2 and account=$3
                  order by machine_id, harness",
            )
            .bind(owner_id)
            .bind(GO_SUBSCRIPTION)
            .bind(&pair.account)
            .fetch_all(&mut *conn)
            .await?;
            let wanted: Vec<(Uuid, String)> = scopes
                .iter()
                .map(|scope| (scope.machine_id, scope.harness.clone()))
                .collect();
            return if mapped == wanted {
                Ok(ConversionOutcome::Replayed)
            } else {
                Err(QuotaLifecycleError::Conflict(
                    "conversion confirmation scopes differ",
                ))
            };
        }
        return Err(QuotaLifecycleError::Conflict(
            "pair already has another lifecycle",
        ));
    }

    // Доверенная машина опросчика отделена от старых областей исполнения:
    // переключение возможно только по строго текущему успешному снимку именно
    // этой машины. Проверки остановки старых ходов и дренаж канала — часть
    // будущей транзакции #422/#452 до вызова этого помощника.
    let current = match current_go_snapshot_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        now,
        StdDuration::from_secs(300),
    )
    .await?
    {
        Ok(current) => current,
        Err(SnapshotReject::Missing | SnapshotReject::SourceMissing) => {
            return Err(QuotaLifecycleError::NoSuccessfulPoll);
        }
        Err(reason) => return Err(QuotaLifecycleError::SnapshotRejected(reason.as_str())),
    };
    if current.snapshot.machine_id != confirmation.polling_machine_id {
        return Err(QuotaLifecycleError::SnapshotRejected("polling_machine"));
    }

    for scope in &scopes {
        let mapped: Option<String> = sqlx::query_scalar(
            "select account from quota_pair_legacy_scopes
              where owner_id=$1 and provider=$2 and machine_id=$3 and harness=$4",
        )
        .bind(owner_id)
        .bind(GO_SUBSCRIPTION)
        .bind(scope.machine_id)
        .bind(&scope.harness)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(mapped) = mapped {
            let active_legacy = free_tier::active_in_tx(&mut *conn, scope.machine_id, now)
                .await?
                .into_iter()
                .any(|row| row.harness == scope.harness && row.provider == GO_SUBSCRIPTION);
            return Err(if active_legacy && mapped != pair.account {
                QuotaLifecycleError::AmbiguousLegacyFree
            } else {
                QuotaLifecycleError::Conflict("legacy scope already mapped")
            });
        }
    }

    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at,
            confirmation_id, polling_machine_id, updated_at)
         values($1,$2,$3,'named','converted',$4,$5,$6,$4)",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&pair.account)
    .bind(now)
    .bind(confirmation.confirmation_id)
    .bind(confirmation.polling_machine_id)
    .execute(&mut *conn)
    .await?;
    let mut copied = 0;
    for scope in &scopes {
        sqlx::query(
            "insert into quota_pair_legacy_scopes
               (owner_id, provider, account, machine_id, harness, created_at)
             values($1,$2,$3,$4,$5,$6)",
        )
        .bind(owner_id)
        .bind(GO_SUBSCRIPTION)
        .bind(&pair.account)
        .bind(scope.machine_id)
        .bind(&scope.harness)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        copied += free_tier::carry_over_legacy_to_account_in_tx(
            &mut *conn,
            scope.machine_id,
            &scope.harness,
            GO_SUBSCRIPTION,
            &pair.account,
            now,
        )
        .await?;
    }
    // Первый успешный прямой снимок уже лежал в проекции; старый отчёт мог
    // перезаписать её до атомарного переключения. Возвращаем последний
    // авторитетный снимок пары в проекцию, не дублируя историю.
    refresh_projection_from_snapshot_in_tx(&mut *conn, &pair.account, &current.snapshot).await?;
    Ok(ConversionOutcome::Confirmed {
        copied_free_blocks: copied,
    })
}

/// Явная регистрация новой именованной пары B, независимой от старого входа
/// (в том числе `owner`) на той же машине и харнессе. Она не занимает старую
/// область, не копирует и не размножает её бесплатный запрет и не меняет
/// поведение старого канала. Переключение уже работающей подписки на именованный
/// режим выполняет `confirm_legacy_pair_conversion_in_tx` после проверок
/// остановки/дренажа #422/#452; здесь только явное создание новой пары по
/// строго текущему первому успешному снимку доверенной машины опросчика.
pub async fn confirm_fresh_named_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    confirmation: &FreshPairConfirmation,
    now: DateTime<Utc>,
) -> Result<ConversionOutcome, QuotaLifecycleError> {
    if owner_id.is_nil()
        || pair.subscription != GO_SUBSCRIPTION
        || pair.validate().is_err()
        || confirmation.confirmation_id.is_nil()
        || confirmation.polling_machine_id.is_nil()
    {
        return Err(QuotaLifecycleError::Invalid("invalid fresh pair request"));
    }
    let polling_owner: Option<Uuid> =
        sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(confirmation.polling_machine_id)
            .fetch_optional(&mut *conn)
            .await?;
    if polling_owner != Some(owner_id) {
        return Err(QuotaLifecycleError::Invalid("polling machine is not owned"));
    }
    go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &pair.account).await?;
    let existing = sqlx::query_as::<_, (String, Option<Uuid>, String, Option<Uuid>)>(
        "select mode, confirmation_id, origin, polling_machine_id
           from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((mode, confirmation_id, origin, polling_machine_id)) = &existing {
        if mode == "named"
            && *confirmation_id == Some(confirmation.confirmation_id)
            && origin == "fresh"
            && *polling_machine_id == Some(confirmation.polling_machine_id)
        {
            let scopes: i64 = sqlx::query_scalar(
                "select count(*) from quota_pair_legacy_scopes
                  where owner_id=$1 and provider=$2 and account=$3",
            )
            .bind(owner_id)
            .bind(GO_SUBSCRIPTION)
            .bind(&pair.account)
            .fetch_one(&mut *conn)
            .await?;
            return if scopes == 0 {
                Ok(ConversionOutcome::Replayed)
            } else {
                Err(QuotaLifecycleError::Conflict(
                    "fresh pair unexpectedly owns legacy scopes",
                ))
            };
        }
        return Err(QuotaLifecycleError::Conflict(
            "pair already has another lifecycle",
        ));
    }
    // Именованная запись `owner` — только явный перевод прежнего входа, не
    // параллельная регистрация той же квоты. Также не занимаем метку, которая
    // уже принадлежит старому каналу на машине владельца без явного перевода.
    if pair.account == canterlot_proto::limits::OWNER_ACCOUNT {
        return Err(QuotaLifecycleError::Conflict(
            "owner account requires explicit legacy conversion",
        ));
    }
    let legacy_collision: bool = sqlx::query_scalar(
        "select exists(
           select 1 from machine_harnesses h join machines m on m.id=h.machine_id
            where m.owner_id=$1 and h.provider='opencode' and h.account=$2
              and not exists(
                select 1 from quota_pair_legacy_scopes s
                 where s.owner_id=$1 and s.provider='opencode' and s.account=$2
                   and s.machine_id=h.machine_id and s.harness=h.harness))",
    )
    .bind(owner_id)
    .bind(&pair.account)
    .fetch_one(&mut *conn)
    .await?;
    if legacy_collision {
        return Err(QuotaLifecycleError::Conflict(
            "account is already used by the legacy path",
        ));
    }
    let current = match current_go_snapshot_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        now,
        StdDuration::from_secs(300),
    )
    .await?
    {
        Ok(current) => current,
        Err(SnapshotReject::Missing | SnapshotReject::SourceMissing) => {
            return Err(QuotaLifecycleError::NoSuccessfulPoll);
        }
        Err(reason) => return Err(QuotaLifecycleError::SnapshotRejected(reason.as_str())),
    };
    if current.snapshot.machine_id != confirmation.polling_machine_id {
        return Err(QuotaLifecycleError::SnapshotRejected("polling_machine"));
    }
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at,
            confirmation_id, polling_machine_id, updated_at)
         values($1,$2,$3,'named','fresh',$4,$5,$6,$4)",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&pair.account)
    .bind(now)
    .bind(confirmation.confirmation_id)
    .bind(confirmation.polling_machine_id)
    .execute(&mut *conn)
    .await?;
    refresh_projection_from_snapshot_in_tx(&mut *conn, &pair.account, &current.snapshot).await?;
    Ok(ConversionOutcome::Confirmed {
        copied_free_blocks: 0,
    })
}

/// Факты бесплатного запрета именованной пары. Учётная запись читается только
/// в своей области; активный legacy-запрет без однозначного закрепления за этой
/// же парой закрывает путь до выяснения или истечения, но не размножается на
/// учётные записи, чья старая область уже закреплена за другой парой.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeBlockFacts {
    pub blocked: bool,
    pub resets_at: Option<DateTime<Utc>>,
    pub ambiguous_legacy: bool,
}

pub async fn named_pair_free_block_facts_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    provider: &str,
    account: &str,
    now: DateTime<Utc>,
) -> Result<FreeBlockFacts, sqlx::Error> {
    if owner_id.is_nil() || !valid_account(account) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid free block query".into(),
        ));
    }
    let mut facts = FreeBlockFacts {
        blocked: false,
        resets_at: None,
        ambiguous_legacy: false,
    };
    let scoped = free_tier::active_scoped_in_tx(&mut *conn, machine_id, account, now).await?;
    for row in scoped
        .into_iter()
        .filter(|row| row.harness == harness && row.provider == provider)
    {
        facts.blocked = true;
        facts.resets_at = Some(
            facts
                .resets_at
                .map_or(row.resets_at, |known| known.max(row.resets_at)),
        );
    }
    if provider != GO_SUBSCRIPTION {
        return Ok(facts);
    }
    let origin: Option<String> = sqlx::query_scalar(
        "select origin from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    if origin.as_deref() == Some("fresh") {
        return Ok(facts);
    }
    let legacy: Vec<free_tier::FreeTierExhaustion> =
        free_tier::active_scoped_in_tx(&mut *conn, machine_id, free_tier::LEGACY_ACCOUNT, now)
            .await?
            .into_iter()
            .filter(|row| row.harness == harness && row.provider == provider)
            .collect();
    if legacy.is_empty() {
        return Ok(facts);
    }
    let mapped: Option<String> = sqlx::query_scalar(
        "select account from quota_pair_legacy_scopes
          where owner_id=$1 and provider=$2 and machine_id=$3 and harness=$4",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(machine_id)
    .bind(harness)
    .fetch_optional(&mut *conn)
    .await?;
    match mapped.as_deref() {
        Some(other) if other != account => {}
        Some(_) => {
            for row in legacy {
                facts.blocked = true;
                facts.resets_at = Some(
                    facts
                        .resets_at
                        .map_or(row.resets_at, |known| known.max(row.resets_at)),
                );
            }
        }
        None => {
            facts.ambiguous_legacy = true;
            for row in legacy {
                facts.blocked = true;
                facts.resets_at = Some(
                    facts
                        .resets_at
                        .map_or(row.resets_at, |known| known.max(row.resets_at)),
                );
            }
        }
    }
    Ok(facts)
}

/// Учётная область бесплатного запрета для факта `LimitReached`: именованная
/// пара пишет в свою запись, непереведённая — в прежнюю legacy-область.
pub async fn free_tier_scope_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<String, sqlx::Error> {
    if is_named_pair_in_tx(&mut *conn, owner_id, provider, account).await? {
        Ok(account.to_owned())
    } else {
        Ok(free_tier::LEGACY_ACCOUNT.to_owned())
    }
}

/// Отметить реальный отказ окна у активного эпизода: позже прямой опрос обязан
/// быть инициирован не раньше этой границы.
pub async fn record_episode_refusal_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    window: Window,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update quota_episodes
            set last_refusal_at=greatest(
                coalesce(last_refusal_at, opened_at), $5)
          where owner_id=$1 and subscription=$2 and account=$3
            and kind='quota' and window_kind=$4 and state='active'",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .bind(window.as_str())
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Проверка сброса удержания именованной пары Go. Реального отказа мало: нужен
/// прямой опрос, начатый хабом после отказа и не раньше старого срока сброса,
/// с тремя окнами `ok` ниже предела, новым сроком целевого окна и без более
/// позднего отказа. Неизвестный срок или отсутствие эпизода — ручное
/// разбирательство, а не угаданное окно.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedResetCheck {
    Verified,
    NotReset,
    NoReading,
    Manual,
}

pub(crate) fn snapshot_window(
    snapshot: &go_usage::PublishedSnapshot,
    window: Window,
) -> Option<&go_usage::WindowSnapshot> {
    match window {
        Window::FiveHour => Some(&snapshot.rolling),
        Window::Weekly => Some(&snapshot.weekly),
        Window::Monthly => Some(&snapshot.monthly),
        Window::WeeklyFable => None,
    }
}

pub(crate) fn window_ok(window: &go_usage::WindowSnapshot) -> bool {
    window.status == WindowStatus::Ok && window.percent < 100
}

pub(crate) fn snapshot_proves_episode_reset(
    snapshot: &go_usage::PublishedSnapshot,
    state: &go_usage::PollState,
    window: Window,
    old_reset: DateTime<Utc>,
    refusal_at: DateTime<Utc>,
) -> bool {
    let Some(source) = state.source else {
        return false;
    };
    if snapshot.machine_id != source.machine_id
        || snapshot.profile_id != source.profile_id
        || snapshot.binding_revision != source.binding_revision
    {
        return false;
    }
    if snapshot.hub_started_at < refusal_at || snapshot.hub_started_at < old_reset {
        return false;
    }
    let Some(target) = snapshot_window(snapshot, window) else {
        return false;
    };
    if !window_ok(target) || target.resets_at <= old_reset {
        return false;
    }
    window_ok(&snapshot.rolling) && window_ok(&snapshot.weekly) && window_ok(&snapshot.monthly)
}

fn window_from_db(value: &str) -> Option<Window> {
    match value {
        "five_hour" => Some(Window::FiveHour),
        "weekly" => Some(Window::Weekly),
        "monthly" => Some(Window::Monthly),
        "weekly_fable" => Some(Window::WeeklyFable),
        _ => None,
    }
}

/// Есть ли у именованной платной пары действующий отказ/удержание, который ещё
/// не доказан успешным снимком текущего источника. Неизвестный срок и
/// неоднозначное свидетельство не снимают запрет; действующее удержание очереди
/// тоже остаётся жёстким до реального снятия.
pub(crate) async fn paid_hard_hold_active_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    if owner_id.is_nil() || pair.validate().is_err() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid paid hold pair".into(),
        ));
    }
    type EpisodeRow = (
        String,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
    );
    let episodes: Vec<EpisodeRow> = sqlx::query_as(
        "select window_kind, resets_at, opened_at, last_refusal_at
           from quota_episodes
          where owner_id=$1 and subscription=$2 and account=$3
            and kind='quota' and state='active'",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?;
    if !episodes.is_empty() {
        let current = current_go_snapshot_in_tx(
            &mut *conn,
            owner_id,
            &pair.account,
            now,
            StdDuration::from_secs(5 * 60),
        )
        .await?;
        let Ok(current) = current else {
            return Ok(true);
        };
        for (window_kind, resets_at, opened_at, last_refusal_at) in episodes {
            let Some(window) = window_from_db(&window_kind) else {
                return Ok(true);
            };
            let Some(old_reset) = resets_at else {
                return Ok(true);
            };
            let refusal_at = last_refusal_at.unwrap_or(opened_at);
            if !snapshot_proves_episode_reset(
                &current.snapshot,
                &current.state,
                window,
                old_reset,
                refusal_at,
            ) {
                return Ok(true);
            }
        }
    }
    type QueueReasonsRow = (
        sqlx::types::Json<Vec<crate::model::HoldReason>>,
        sqlx::types::Json<Vec<crate::model::PauseReason>>,
    );
    let rows: Vec<QueueReasonsRow> = sqlx::query_as(
        "select q.hold_reasons, q.pause_reasons
           from conversations c join queue_state q on q.conversation_id=c.id
          where c.owner_id=$1 and not q.closed",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    for (holds, pauses) in rows {
        if holds.0.iter().any(|hold| match hold {
            crate::model::HoldReason::QuotaExhausted {
                provider,
                account,
                unmetered,
                ..
            } => provider == &pair.subscription && account == &pair.account && !*unmetered,
            _ => false,
        }) {
            return Ok(true);
        }
        if pauses.0.iter().any(|pause| match pause {
            crate::model::PauseReason::LimitReached {
                provider: Some(provider),
                account,
                unmetered,
                ..
            } => provider == &pair.subscription && account == &pair.account && !*unmetered,
            _ => false,
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn check_named_go_reset_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
    window: Window,
    wake_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<NamedResetCheck, sqlx::Error> {
    if owner_id.is_nil() || provider != GO_SUBSCRIPTION || !valid_account(account) {
        return Ok(NamedResetCheck::Manual);
    }
    type RefusalEpisodeRow = (
        Uuid,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    );
    let episode: Option<RefusalEpisodeRow> = sqlx::query_as(
        "select id, opened_at, resets_at, last_refusal_at
               from quota_episodes
              where owner_id=$1 and subscription=$2 and account=$3
                and kind='quota' and window_kind=$4 and state='active'
              order by opened_at desc, id desc limit 1",
    )
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .bind(window.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, opened_at, Some(old_reset), last_refusal_at)) = episode else {
        // Без активного эпизода или известной границы сброса нельзя доказать,
        // что низкое показание относится к новому окну после реального отказа.
        return Ok(NamedResetCheck::Manual);
    };
    let refusal_at = last_refusal_at.unwrap_or(opened_at);
    if wake_at > now {
        return Ok(NamedResetCheck::NotReset);
    }
    let current = match current_go_snapshot_in_tx(
        &mut *conn,
        owner_id,
        account,
        now,
        StdDuration::from_secs(300),
    )
    .await?
    {
        Ok(current) => current,
        Err(SnapshotReject::Missing | SnapshotReject::SourceMissing) => {
            return Ok(NamedResetCheck::NoReading);
        }
        Err(_) => return Ok(NamedResetCheck::NotReset),
    };
    if !snapshot_proves_episode_reset(
        &current.snapshot,
        &current.state,
        window,
        old_reset,
        refusal_at,
    ) {
        return Ok(NamedResetCheck::NotReset);
    }
    Ok(NamedResetCheck::Verified)
}

/// Факты запаса для Авто и явного выбора #431. Порог передаёт вызывающий;
/// резерв здесь только явный факт и автоматически не вычитается.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomFacts {
    pub margins: [f64; 3],
    pub margin: f64,
    pub turn_cost: u8,
    pub active_paid: u64,
    pub awaiting_reflection_paid: u64,
    pub unobserved: u64,
    pub score: f64,
    pub positive: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectorAccountFacts {
    pub pair: QuotaPair,
    pub source_mode: PairSourceMode,
    pub eligibility: go_selection::AccountEligibility,
    pub eligibility_reason: Option<&'static str>,
    pub status: go_selection::AccountStatus,
    pub windows: go_selection::PaidWindows,
    pub last_success_snapshot: Option<go_usage::PublishedSnapshot>,
    pub free_block: FreeBlockFacts,
    pub reserve_active: bool,
    pub reserve_resets_at: Option<DateTime<Utc>>,
    pub workload: crate::quota_turns::TurnWorkload,
    pub headroom: Option<HeadroomFacts>,
    pub snapshot_age_seconds: Option<i64>,
    pub snapshot_current: bool,
    pub auto_fresh: bool,
    pub paid_hard_hold: bool,
}

pub struct SelectorFactsRequest<'a> {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: &'a str,
    pub account: &'a str,
    pub pair: &'a QuotaPair,
    pub billing: go_selection::BillingEvidence,
    pub thresholds: go_selection::EffectiveThresholds,
    pub expected_minutes: i64,
    pub stale_after: StdDuration,
    pub turn_cost: go_selection::TurnCost,
    pub now: DateTime<Utc>,
}

fn forecast_verdict(
    forecast: Option<crate::limits_forecast::Forecast>,
    used_percent: f64,
    resets_at: DateTime<Utc>,
    threshold: f64,
    expected_minutes: i64,
    now: DateTime<Utc>,
) -> go_selection::ForecastVerdict {
    let Some(forecast) = forecast else {
        return go_selection::ForecastVerdict::NoForecast;
    };
    let task_end = now + Duration::minutes(expected_minutes);
    if resets_at <= task_end {
        return go_selection::ForecastVerdict::Clear;
    }
    let pace = forecast.pace_permille_per_hour() / 10.0;
    let projected = used_percent + pace * expected_minutes as f64 / 60.0;
    if projected > threshold {
        go_selection::ForecastVerdict::Blocked {
            reason: format!(
                "projected {:.1}% over threshold {:.1}%",
                projected, threshold
            ),
        }
    } else {
        go_selection::ForecastVerdict::Clear
    }
}

#[allow(clippy::too_many_arguments)]
async fn load_window_reading(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    window: Window,
    snapshot: &go_usage::PublishedSnapshot,
    fresh: bool,
    threshold: f64,
    expected_minutes: i64,
    now: DateTime<Utc>,
) -> Result<Option<go_selection::WindowReading>, sqlx::Error> {
    let Some(window_snapshot) = snapshot_window(snapshot, window) else {
        return Ok(None);
    };
    if !threshold.is_finite() || !(0.0..=100.0).contains(&threshold) {
        return Ok(Some(go_selection::WindowReading {
            used_percent: f64::from(window_snapshot.percent),
            freshness: if fresh {
                go_selection::Freshness::Fresh
            } else {
                go_selection::Freshness::Stale
            },
            status: go_selection::WindowStatus::Unknown,
            forecast: go_selection::ForecastVerdict::NoForecast,
        }));
    }
    let forecast = crate::limits_forecast::load(
        &mut *conn,
        provider,
        account,
        window,
        crate::limits_forecast::Reading {
            used_permille: u16::from(window_snapshot.percent) * 10,
            resets_at: Some(window_snapshot.resets_at),
            observed_at: snapshot.worker_fetched_at,
        },
        now,
    )
    .await?;
    let used_percent = f64::from(window_snapshot.percent);
    let status = match window_snapshot.status {
        WindowStatus::RateLimited => go_selection::WindowStatus::RateLimited,
        WindowStatus::Ok if window_snapshot.percent >= 100 => go_selection::WindowStatus::Exhausted,
        WindowStatus::Ok => go_selection::WindowStatus::Ok,
    };
    Ok(Some(go_selection::WindowReading {
        used_percent,
        freshness: if fresh {
            go_selection::Freshness::Fresh
        } else {
            go_selection::Freshness::Stale
        },
        status,
        forecast: forecast_verdict(
            forecast,
            used_percent,
            window_snapshot.resets_at,
            threshold,
            expected_minutes,
            now,
        ),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn load_windows_for_snapshot(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    snapshot: &go_usage::PublishedSnapshot,
    fresh: bool,
    thresholds: go_selection::EffectiveThresholds,
    expected_minutes: i64,
    now: DateTime<Utc>,
) -> Result<go_selection::PaidWindows, sqlx::Error> {
    Ok(go_selection::PaidWindows {
        five_hour: load_window_reading(
            &mut *conn,
            provider,
            account,
            Window::FiveHour,
            snapshot,
            fresh,
            thresholds.five_hour,
            expected_minutes,
            now,
        )
        .await?,
        weekly: load_window_reading(
            &mut *conn,
            provider,
            account,
            Window::Weekly,
            snapshot,
            fresh,
            thresholds.weekly,
            expected_minutes,
            now,
        )
        .await?,
        monthly: load_window_reading(
            &mut *conn,
            provider,
            account,
            Window::Monthly,
            snapshot,
            fresh,
            thresholds.monthly,
            expected_minutes,
            now,
        )
        .await?,
    })
}

/// Явные факты пары для будущего селектора #431: допуск, свежесть и три окна
/// авторитетного прямого снимка, резерв, бесплатный запрет, уникальные ходы и
/// запас/счёт. Старый канал не выдаётся за именованный снимок.
pub async fn load_selector_account_facts_in_tx(
    conn: &mut PgConnection,
    request: &SelectorFactsRequest<'_>,
) -> Result<SelectorAccountFacts, QuotaLifecycleError> {
    if request.owner_id.is_nil()
        || request.machine_id.is_nil()
        || !crate::quota_identity::valid_harness(request.harness)
        || request.pair.subscription != GO_SUBSCRIPTION
        || request.pair.account != request.account
        || request.pair.validate().is_err()
    {
        return Err(QuotaLifecycleError::Invalid(
            "invalid selector facts request",
        ));
    }
    // Один связный снимок пары: ответ публикации и чтение допуска
    // сериализуются замком пары, иначе state и snapshot могут разойтись.
    go_usage::lock_poll_pair_in_tx(&mut *conn, request.owner_id, &request.pair.account).await?;
    let mode = pair_source_mode_in_tx(
        &mut *conn,
        request.owner_id,
        &request.pair.subscription,
        &request.pair.account,
    )
    .await?;
    let state =
        go_usage::load_poll_state_in_tx(&mut *conn, request.owner_id, &request.pair.account)
            .await?;
    let snapshot =
        go_usage::load_latest_snapshot_in_tx(&mut *conn, request.owner_id, &request.pair.account)
            .await?;
    let free_block = named_pair_free_block_facts_in_tx(
        &mut *conn,
        request.owner_id,
        request.machine_id,
        request.harness,
        GO_SUBSCRIPTION,
        request.account,
        request.now,
    )
    .await?;
    let reserve: Option<(bool, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select weekly_reserve_active, weekly_reserve_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(&request.pair.subscription)
    .bind(&request.pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let (reserve_active, reserve_resets_at) = reserve.unwrap_or((false, None));
    let workload =
        crate::quota_turns::turn_workload_in_tx(&mut *conn, request.owner_id, request.pair).await?;

    let strict_limit = request.stale_after.min(StdDuration::from_secs(5 * 60));
    let strict = current_go_snapshot_in_tx(
        &mut *conn,
        request.owner_id,
        &request.pair.account,
        request.now,
        strict_limit,
    )
    .await?;
    let snapshot_current = strict.is_ok();
    let auto_fresh = strict.is_ok();
    let paid_hard_hold =
        paid_hard_hold_active_in_tx(&mut *conn, request.owner_id, request.pair, request.now)
            .await?;
    let source_missing = state.as_ref().and_then(|state| state.source).is_none();
    let (eligibility, eligibility_reason) = if mode != PairSourceMode::Named {
        (
            go_selection::AccountEligibility::Unavailable,
            Some("legacy_pair"),
        )
    } else if request.billing == go_selection::BillingEvidence::Free {
        (go_selection::AccountEligibility::Eligible, None)
    } else if paid_hard_hold {
        (
            go_selection::AccountEligibility::Unavailable,
            Some("paid_hard_hold"),
        )
    } else {
        match &strict {
            Ok(_) => (go_selection::AccountEligibility::Eligible, None),
            Err(SnapshotReject::SourceMissing | SnapshotReject::Missing) => (
                go_selection::AccountEligibility::Unavailable,
                Some(if source_missing {
                    "source_missing"
                } else {
                    "snapshot_missing"
                }),
            ),
            Err(SnapshotReject::SourceMismatch | SnapshotReject::NotLatestSuccess) => (
                go_selection::AccountEligibility::Unavailable,
                Some("snapshot_source_mismatch"),
            ),
            Err(_) => (go_selection::AccountEligibility::Eligible, None),
        }
    };
    let status = if state
        .as_ref()
        .is_some_and(|state| state.last_failure.is_some())
    {
        go_selection::AccountStatus::Error
    } else if snapshot.is_none() || source_missing {
        go_selection::AccountStatus::Unknown
    } else {
        go_selection::AccountStatus::Ready
    };
    let snapshot_age_seconds = snapshot.as_ref().map(|snapshot| {
        request
            .now
            .signed_duration_since(snapshot.hub_started_at)
            .num_seconds()
    });
    let windows = match (&strict, snapshot.as_ref()) {
        (Ok(current), _) => {
            load_windows_for_snapshot(
                &mut *conn,
                &request.pair.subscription,
                &request.pair.account,
                &current.snapshot,
                true,
                request.thresholds,
                request.expected_minutes,
                request.now,
            )
            .await?
        }
        (Err(SnapshotReject::WindowNotOk), Some(raw)) => {
            load_windows_for_snapshot(
                &mut *conn,
                &request.pair.subscription,
                &request.pair.account,
                raw,
                false,
                request.thresholds,
                request.expected_minutes,
                request.now,
            )
            .await?
        }
        _ => go_selection::PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        },
    };
    let headroom = if strict.is_ok() {
        headroom_facts(request.thresholds, &windows, workload, request.turn_cost)
    } else {
        None
    };
    Ok(SelectorAccountFacts {
        pair: request.pair.clone(),
        source_mode: mode,
        eligibility,
        eligibility_reason,
        status,
        windows,
        last_success_snapshot: snapshot,
        free_block,
        reserve_active,
        reserve_resets_at,
        workload,
        headroom,
        snapshot_age_seconds,
        snapshot_current,
        auto_fresh,
        paid_hard_hold,
    })
}

/// Явный расчёт запаса Авто: минимум эффективного порога минус расход по трём
/// окнам, затем вычет K за каждый активный/ожидающий ход и будущий запуск.
/// Явный выбор эти факты не добавляет к своим проверкам.
pub fn headroom_facts(
    thresholds: go_selection::EffectiveThresholds,
    windows: &go_selection::PaidWindows,
    workload: crate::quota_turns::TurnWorkload,
    turn_cost: go_selection::TurnCost,
) -> Option<HeadroomFacts> {
    let values = [
        (thresholds.five_hour, windows.five_hour.as_ref()?),
        (thresholds.weekly, windows.weekly.as_ref()?),
        (thresholds.monthly, windows.monthly.as_ref()?),
    ];
    let mut margins = [0.0; 3];
    for (index, (threshold, reading)) in values.into_iter().enumerate() {
        if !threshold.is_finite()
            || !(0.0..=100.0).contains(&threshold)
            || !reading.used_percent.is_finite()
        {
            return None;
        }
        margins[index] = threshold - reading.used_percent;
    }
    let margin = margins.iter().copied().fold(f64::INFINITY, f64::min);
    let unobserved = workload.unobserved_paid();
    let k = turn_cost.get();
    let score = margin - f64::from(k) * (unobserved as f64 + 1.0);
    Some(HeadroomFacts {
        margins,
        margin,
        turn_cost: k,
        active_paid: workload.active_paid,
        awaiting_reflection_paid: workload.awaiting_reflection_paid,
        unobserved,
        score,
        positive: score > 0.0,
    })
}

#[cfg(test)]
mod tests;
