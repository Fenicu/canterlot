use std::collections::BTreeSet;

pub use crate::crunch::LimitReachedEffect;
pub use crate::limits_forecast::Forecast;
use crate::{
    blocks::ExecutionRef,
    config::LimitsConfig,
    delivery::LockedQueue,
    events::{self, NewEvent, Scope},
    model::PauseReason,
    quota_identity::QuotaPair,
    session::{
        Availability, CAPABILITY_GO_LEGACY_SUPPRESSION_V1, CAPABILITY_PILOT_V1,
        LegacyControlChannel, Registry,
    },
    subscription_registry::{self, subscription_of},
};
use canterlot_proto::worker::v1::{
    ControlDown, HarnessInfo, LimitDataConfidence, LimitReached, LimitWindow,
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

/// Допустимое опережение часов машины: более позднее показание прижимается к now,
/// иначе один сдвиг часов вперёд делал бы несвежими все настоящие показания.
const FUTURE_TOLERANCE: chrono::TimeDelta = chrono::TimeDelta::minutes(2);

fn clamp_to_now(observed_at: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    if observed_at > now + FUTURE_TOLERANCE {
        now
    } else {
        observed_at
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[schema(as = LimitWindowKind)]
pub enum Window {
    FiveHour,
    Weekly,
    Monthly,
    WeeklyFable,
}
impl Window {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FiveHour => "five_hour",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::WeeklyFable => "weekly_fable",
        }
    }
    pub fn from_proto(value: i32) -> Result<Self, sqlx::Error> {
        match LimitWindow::try_from(value) {
            Ok(LimitWindow::FiveHour) => Ok(Self::FiveHour),
            Ok(LimitWindow::Weekly) => Ok(Self::Weekly),
            Ok(LimitWindow::Monthly) => Ok(Self::Monthly),
            Ok(LimitWindow::WeeklyFable) => Ok(Self::WeeklyFable),
            _ => Err(sqlx::Error::InvalidArgument("invalid limit window".into())),
        }
    }
    pub(crate) fn proto(self) -> i32 {
        match self {
            Self::FiveHour => LimitWindow::FiveHour as i32,
            Self::Weekly => LimitWindow::Weekly as i32,
            Self::Monthly => LimitWindow::Monthly as i32,
            Self::WeeklyFable => LimitWindow::WeeklyFable as i32,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservationSource {
    Session,
    Poll,
}
/// Точность показаний провайдера. `estimated` приходит от CodexBar, когда он считает
/// расход по локальным журналам, а не по данным провайдера.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DataConfidence {
    Exact,
    Estimated,
}
impl DataConfidence {
    pub fn from_proto(value: i32) -> Self {
        match LimitDataConfidence::try_from(value) {
            Ok(LimitDataConfidence::Estimated) => Self::Estimated,
            _ => Self::Exact,
        }
    }
    pub fn from_stored(value: &str) -> Self {
        if value == "estimated" {
            Self::Estimated
        } else {
            Self::Exact
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Estimated => "estimated",
        }
    }
    pub(crate) fn proto(self) -> i32 {
        match self {
            Self::Exact => LimitDataConfidence::Exact as i32,
            Self::Estimated => LimitDataConfidence::Estimated as i32,
        }
    }
}
#[derive(Clone)]
pub struct Observation {
    pub provider: String,
    /// Учётная запись провайдера, которой принадлежит показание; ставит воркер.
    pub account: String,
    pub window: Window,
    pub used_permille: u16,
    pub resets_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
    pub source: ObservationSource,
    pub data_confidence: DataConfidence,
    pub machine_id: Uuid,
    pub execution_id: Option<Uuid>,
}
pub struct Recorded {
    pub snapshot_stored: bool,
    pub provider_changed: bool,
    /// Равное показание поверх давно не обновлявшегося: клиенту нужна новая отметка времени.
    pub refreshed: bool,
    pub stale: bool,
}
/// Равные показания чаще этого срока событие не порождают, иначе опрос каждые несколько минут забил бы ленту.
const REFRESH_EVENT_GAP: chrono::Duration = chrono::Duration::seconds(120);
#[derive(Debug, Serialize)]
pub struct ProviderLimits {
    pub provider: String,
    /// Учётная запись провайдера: у одного провайдера на машинах владельца их может быть несколько.
    pub account: String,
    /// Подпись тарифа подписки; `None` — источник тарифа не называл.
    pub plan: Option<String>,
    pub weekly: Option<WindowState>,
    pub five_hour: Option<WindowState>,
    pub monthly: Option<WindowState>,
    pub weekly_fable: Option<WindowState>,
    pub weekly_reserve_active: bool,
    pub weekly_reserve_resets_at: Option<DateTime<Utc>>,
    /// У провайдера нет пятичасового окна: клиенты прячут счётчик, история остаётся.
    pub five_hour_absent: bool,
    pub five_hour_absent_at: Option<DateTime<Utc>>,
    /// Точность последнего показания; старые записи без поля считаются точными.
    pub data_confidence: DataConfidence,
    /// Конец входа провайдера на машинах этой учётной записи (самый ранний): у провайдера
    /// нет окна для этой даты, она приходит из кадров `result`. `None` — дата неизвестна.
    /// Поле для клиентов, которые ещё не читают `machine_credentials`.
    pub credential_expires_at: Option<DateTime<Utc>>,
    /// Сбросы лимитов с самой свежей машины этой учётной записи; `None` — провайдер о них молчит.
    /// Поле для клиентов, которые ещё не читают `machine_credits`.
    pub credits: Option<Credits>,
    /// Конец входа по машинам: у каждой машины он свой, и в одну строку не сливается.
    pub machine_credentials: Vec<MachineCredential>,
    /// Сбросы лимитов по машинам.
    pub machine_credits: Vec<MachineCredits>,
    /// Публичный статус провайдера; `None`, пока хаб его не опрашивал.
    #[serde(skip)]
    pub status: Option<crate::provider_status::Status>,
    /// Прямой опрос OpenCode Go: опросчик, потребители, времена, сбой и активная попытка.
    pub direct: Option<DirectPoll>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription: Option<crate::go_sources::GoSubscriptionReading>,
}
impl ProviderLimits {
    /// У пары есть хоть одно окно лимита. Pi лимитов не отдаёт: его строка, созданная
    /// запуском сессии, не показывается, пока ни одного окна нет.
    pub fn has_windows(&self) -> bool {
        [
            self.five_hour.as_ref(),
            self.weekly.as_ref(),
            self.weekly_fable.as_ref(),
            self.monthly.as_ref(),
        ]
        .iter()
        .any(|window| window.is_some())
    }
}

#[derive(Debug, Serialize)]
pub struct WindowState {
    pub used_permille: u16,
    pub resets_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
    /// Прогноз по темпу; `None` — данных мало или окно без времени сброса.
    pub forecast: Option<crate::limits_forecast::Forecast>,
    /// Явный статус окна прямого опроса; `None` у прежнего канала.
    #[serde(skip)]
    pub status: Option<crate::go_usage::WindowStatus>,
}

/// Машина, назначенная опросчиком пары.
#[derive(Clone, Debug, Serialize)]
pub struct DirectMachine {
    pub machine_id: Uuid,
    pub machine_name: String,
}

/// Машина и харнесс, объявленные потребителями пары.
#[derive(Clone, Debug, Serialize)]
pub struct DirectConsumer {
    pub machine_id: Uuid,
    pub machine_name: String,
    pub harness: String,
}

/// Типизированный сбой последней попытки прямого опроса без ключей и путей.
#[derive(Clone, Debug, Serialize)]
pub struct DirectFailure {
    pub code: String,
    pub at: DateTime<Utc>,
    pub retry_after_seconds: Option<u32>,
}

/// Данные прямого опроса пары для чтения владельцем.
#[derive(Clone, Debug, Serialize)]
pub struct DirectPoll {
    pub poller: Option<DirectMachine>,
    pub consumers: Vec<DirectConsumer>,
    pub started_at: Option<DateTime<Utc>>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub received_at: Option<DateTime<Utc>>,
    pub failure: Option<DirectFailure>,
    pub in_flight: bool,
}

/// Машина `pc.machine_id` относится к учётной записи `$3` провайдера `pc.provider`: её харнесс
/// этого провайдера держит такую метку. Машина без харнесса провайдера (вход или сбросы
/// пришли раньше отчёта машины) — `owner`.
macro_rules! account_of_machine {
    () => {
        "(exists(select 1 from machine_harnesses h where h.machine_id=pc.machine_id and h.provider=pc.provider and h.account=$3) or ($3='owner' and not exists(select 1 from machine_harnesses h where h.machine_id=pc.machine_id and h.provider=pc.provider)))"
    };
}

/// Конец входа на одной машине.
#[derive(Debug, Clone, Serialize)]
pub struct MachineCredential {
    pub machine_id: Uuid,
    pub machine_name: String,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Сбросы лимитов, о которых сообщила одна машина.
#[derive(Debug, Clone, Serialize)]
pub struct MachineCredits {
    pub machine_id: Uuid,
    pub machine_name: String,
    #[serde(flatten)]
    pub credits: Credits,
}

/// Строка состояния пары (провайдер, учётная запись). Блокировки таких строк берутся
/// в отсортированном порядке пар, как и раньше строк провайдеров.
pub(crate) async fn lock_provider(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into provider_limits(provider,account) values($1,$2) on conflict do nothing",
    )
    .bind(provider)
    .bind(account)
    .execute(&mut *conn)
    .await?;
    sqlx::query("select provider from provider_limits where provider=$1 and account=$2 for update")
        .bind(provider)
        .bind(account)
        .fetch_one(conn)
        .await?;
    Ok(())
}
/// Блокирует уже существующую строку пары, не создавая пустую строку показаний.
/// Нужна сверке очередей и каталога: она не должна добавлять провайдеров в отчёт.
pub(crate) async fn lock_provider_existing(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
) -> Result<bool, sqlx::Error> {
    let row: Option<String> = sqlx::query_scalar(
        "select provider from provider_limits where provider=$1 and account=$2 for update",
    )
    .bind(provider)
    .bind(account)
    .fetch_optional(conn)
    .await?;
    Ok(row.is_some())
}

/// Разделяемая блокировка строки пары: создание и возобновление сессии против правила резерва.
pub(crate) async fn share_provider(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into provider_limits(provider,account) values($1,$2) on conflict do nothing",
    )
    .bind(provider)
    .bind(account)
    .execute(&mut *conn)
    .await?;
    sqlx::query("select provider from provider_limits where provider=$1 and account=$2 for share")
        .bind(provider)
        .bind(account)
        .fetch_one(conn)
        .await?;
    Ok(())
}

/// Учётная запись харнесса машины по его строке в каталоге; нет строки — `owner`.
pub async fn harness_account(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
) -> Result<String, sqlx::Error> {
    let account: Option<String> = sqlx::query_scalar(
        "select account from machine_harnesses where machine_id=$1 and harness=$2",
    )
    .bind(machine_id)
    .bind(harness)
    .fetch_optional(conn)
    .await?;
    Ok(account.unwrap_or_else(crate::model::owner_account))
}

/// Учётные записи, под которыми машина предлагает провайдера; не предлагает — `owner`.
pub async fn machine_accounts(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut accounts: Vec<String> = offerings(conn, None, Some(machine_id))
        .await?
        .into_iter()
        .filter(|o| o.provider == provider)
        .map(|o| o.account)
        .collect();
    if accounts.is_empty() {
        accounts.push(crate::model::owner_account());
    }
    Ok(accounts)
}

/// Учётная запись факта лимита. Воркер ставит её сам, и хаб при приёме её не ищет, поэтому
/// порядок отчётов и повтор журнала показание не перепутают. Факт без метки (старый воркер)
/// считается `owner`, если сохранённые строки харнессов машины не называют для провайдера
/// другую: тогда его владелец неизвестен, и факт отбрасывается (`None`).
pub async fn fact_account(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
    stamped: &str,
) -> Result<Option<String>, sqlx::Error> {
    if !stamped.is_empty() && !canterlot_proto::limits::valid_account(stamped) {
        return Err(sqlx::Error::InvalidArgument("invalid limit account".into()));
    }
    let account = fact_account_quiet(conn, machine_id, provider, stamped).await?;
    if account.is_none() {
        tracing::warn!(
            kind = "limit_fact_unstamped_dropped",
            provider,
            "limit fact without an account dropped: the machine declares another account for the provider"
        );
    }
    Ok(account)
}

/// Подтверждённая текущим отчётом старая область OpenCode для этой машины.
async fn opencode_legacy_scope(
    conn: &mut PgConnection,
    machine_id: Uuid,
    account: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(
           select 1 from machine_harnesses
            where machine_id=$1 and provider='opencode' and account=$2)",
    )
    .bind(machine_id)
    .bind(account)
    .fetch_one(conn)
    .await
}

/// Живые пары текущего отчёта машины: провайдер каждого харнесса и подписки его
/// текущих моделей под состоявшейся меткой этого отчёта. Явная допустимая метка
/// авторитетна; пустая — только однозначная историческая `owner` без прежней
/// чужой метки у этого харнесса или его провайдеров; негодная не даёт прав.
/// Сохранённая для показа метка сюда не подставляется.
fn report_harness_account(
    harness: &HarnessInfo,
    offered: &[String],
    previous: &[(String, String, String)],
) -> Option<String> {
    if harness.account.is_empty() {
        let legacy_is_ambiguous =
            previous
                .iter()
                .any(|(old_harness, old_provider, old_account)| {
                    old_account != canterlot_proto::limits::OWNER_ACCOUNT
                        && (old_harness == &harness.harness
                            || offered.iter().any(|provider| provider == old_provider))
                });
        return (!legacy_is_ambiguous).then(|| canterlot_proto::limits::OWNER_ACCOUNT.to_owned());
    }
    canterlot_proto::limits::valid_account(&harness.account).then(|| harness.account.clone())
}

pub(crate) fn report_harness_scope(
    harnesses: &[HarnessInfo],
    previous: &[(String, String, String)],
) -> Vec<(String, String)> {
    let mut out = BTreeSet::new();
    for harness in harnesses {
        let subscriptions = harness
            .models
            .iter()
            .filter_map(|model| subscription_of(&harness.harness, &model.id))
            .filter(|subscription| !known_provider(subscription.id))
            .map(|subscription| subscription.id.to_owned());
        let offered: Vec<String> = subscriptions.chain([harness.provider.clone()]).collect();
        let Some(account) = report_harness_account(harness, &offered, previous) else {
            continue;
        };
        for provider in offered {
            out.insert((provider, account.clone()));
        }
    }
    out.into_iter().collect()
}

/// То же без предупреждения и без ошибки на негодной метке (`None`): им блокируют строки пар
/// до разбора записей, а разбор уже называет причину.
pub async fn fact_account_quiet(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
    stamped: &str,
) -> Result<Option<String>, sqlx::Error> {
    if !stamped.is_empty() {
        if !canterlot_proto::limits::valid_account(stamped) {
            return Ok(None);
        }
        if provider == "opencode" && !opencode_legacy_scope(conn, machine_id, stamped).await? {
            tracing::debug!(
                kind = "limit_fact_address_rejected",
                provider,
                reason = "unconfirmed_legacy_scope",
                "opencode limit fact for an address not confirmed by the current report dropped"
            );
            return Ok(None);
        }
        return Ok(Some(stamped.to_owned()));
    }
    let foreign = offerings(conn, None, Some(machine_id))
        .await?
        .into_iter()
        .any(|o| o.provider == provider && o.account != canterlot_proto::limits::OWNER_ACCOUNT);
    let account = (!foreign).then(crate::model::owner_account);
    if provider == "opencode"
        && let Some(account) = &account
        && !opencode_legacy_scope(conn, machine_id, account).await?
    {
        return Ok(None);
    }
    Ok(account)
}
pub async fn record_observation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    o: &Observation,
    now: DateTime<Utc>,
    config: &LimitsConfig,
    correlation_id: Uuid,
) -> Result<Recorded, sqlx::Error> {
    let result = record_in_tx(conn, owner_id, o, now, config, true, correlation_id).await?;
    if result.provider_changed || result.refreshed {
        emit_changed(
            conn,
            owner_id,
            &o.provider,
            &o.account,
            o.window,
            correlation_id,
        )
        .await?;
    }
    Ok(result)
}
type StoredReading = (
    Option<i32>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    String,
);

pub(crate) fn known_provider(provider: &str) -> bool {
    !canterlot_proto::harness::harnesses_of(provider).is_empty()
}
/// Провайдер, у которого бывают показания лимитов: подписка реестра или провайдер харнесса.
pub(crate) fn has_readings(provider: &str) -> bool {
    subscription_registry::by_id(provider).is_some() || known_provider(provider)
}
/// Маркер занятого per-pair advisory при попытке взять его без ожидания под очередью.
pub(crate) const WEEKLY_ADVISORY_BUSY: &str = "weekly pair advisory busy";

#[derive(Clone, Copy)]
enum WeeklyAdvisoryMode {
    Blocking,
    Prelocked,
}

/// Общий ключ и порядок недельного advisory: владелец, провайдер, учётная запись.
pub(crate) async fn lock_limit_pair_advisory_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended(
            'canterlot:limit-pair:' || $1::text || ':' || $2 || ':' || $3, 0))",
    )
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn try_lock_limit_pair_advisory_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<bool, sqlx::Error> {
    let held: bool = sqlx::query_scalar(
        "select pg_try_advisory_xact_lock(hashtextextended(
            'canterlot:limit-pair:' || $1::text || ':' || $2 || ':' || $3, 0))",
    )
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    Ok(held)
}

/// Отсортированный набор пар (BTreeSet) до очередей: одинаковый порядок с
/// предварительным захватом настроек резерва.
pub(crate) async fn lock_limit_pair_advisories_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pairs: &BTreeSet<(String, String)>,
) -> Result<(), sqlx::Error> {
    for (provider, account) in pairs {
        lock_limit_pair_advisory_in_tx(&mut *conn, owner_id, provider, account).await?;
    }
    Ok(())
}

pub(crate) async fn record_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    o: &Observation,
    now: DateTime<Utc>,
    config: &LimitsConfig,
    mapped: bool,
    correlation_id: Uuid,
) -> Result<Recorded, sqlx::Error> {
    record_in_tx_mode(
        conn,
        owner_id,
        o,
        now,
        config,
        mapped,
        correlation_id,
        WeeklyAdvisoryMode::Blocking,
    )
    .await
}

/// Для пакетов SJ и отчётов опроса: недельный advisory уже взят до очередей.
/// Если сопоставление пары изменилось, не ждём под очередью, а возвращаем
/// маркер WEEKLY_ADVISORY_BUSY для безопасного повтора пакета.
pub(crate) async fn record_in_tx_prelocked(
    conn: &mut PgConnection,
    owner_id: Uuid,
    o: &Observation,
    now: DateTime<Utc>,
    config: &LimitsConfig,
    mapped: bool,
    correlation_id: Uuid,
) -> Result<Recorded, sqlx::Error> {
    record_in_tx_mode(
        conn,
        owner_id,
        o,
        now,
        config,
        mapped,
        correlation_id,
        WeeklyAdvisoryMode::Prelocked,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn record_in_tx_mode(
    conn: &mut PgConnection,
    owner_id: Uuid,
    o: &Observation,
    now: DateTime<Utc>,
    config: &LimitsConfig,
    mapped: bool,
    correlation_id: Uuid,
    weekly_mode: WeeklyAdvisoryMode,
) -> Result<Recorded, sqlx::Error> {
    if o.used_permille > 1000
        || !has_readings(&o.provider)
        || !canterlot_proto::limits::valid_account(&o.account)
    {
        return Err(sqlx::Error::InvalidArgument(
            "invalid limit observation".into(),
        ));
    }
    lock_provider(conn, &o.provider, &o.account).await?;
    // После подтверждённого перевода пары старый канал не пишет ни проекцию,
    // ни историю: снимок и проекции ведёт только прямой опрос под замком пары.
    if crate::quota_lifecycle::is_named_pair_in_tx(&mut *conn, owner_id, &o.provider, &o.account)
        .await?
    {
        return Ok(Recorded {
            snapshot_stored: false,
            provider_changed: false,
            refreshed: false,
            stale: true,
        });
    }
    // PostgreSQL хранит микросекунды: сравнение идёт с тем же округлением.
    let observed_at = DateTime::from_timestamp_micros(o.observed_at.timestamp_micros())
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid observation time".into()))?;
    let observed_at = clamp_to_now(observed_at, now);
    let window = o.window.as_str();
    let previous:Option<(i32,Option<DateTime<Utc>>,DateTime<Utc>)>=sqlx::query_as("select used_permille,resets_at,observed_at from limit_snapshots where provider=$1 and account=$3 and window_kind=$2 order by id desc limit 1").bind(&o.provider).bind(window).bind(&o.account).fetch_optional(&mut *conn).await?;
    let interval = chrono::Duration::from_std(config.snapshot_min_interval)
        .map_err(|_| sqlx::Error::InvalidArgument("snapshot interval overflow".into()))?;
    let store = previous.is_none_or(|(used, reset, seen)| {
        used != i32::from(o.used_permille) || reset != o.resets_at || observed_at - seen >= interval
    });
    if store {
        sqlx::query("insert into limit_snapshots(provider,window_kind,used_permille,resets_at,observed_at,received_at,source,machine_id,execution_id,account) values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
 .bind(&o.provider).bind(window).bind(i32::from(o.used_permille)).bind(o.resets_at).bind(observed_at).bind(now).bind(match o.source{ObservationSource::Session=>"session",ObservationSource::Poll=>"poll"}).bind(o.machine_id).bind(o.execution_id).bind(&o.account).execute(&mut *conn).await?;
    }
    let current: Option<StoredReading> = sqlx::query_as(match o.window {
        Window::Weekly => "select weekly_used_permille,weekly_resets_at,weekly_observed_at,data_confidence from provider_limits where provider=$1 and account=$2",
        Window::FiveHour => "select five_hour_used_permille,five_hour_resets_at,five_hour_observed_at,data_confidence from provider_limits where provider=$1 and account=$2",
        Window::Monthly => "select monthly_used_permille,monthly_resets_at,monthly_observed_at,data_confidence from provider_limits where provider=$1 and account=$2",
        Window::WeeklyFable => "select weekly_fable_used_permille,weekly_fable_resets_at,weekly_fable_observed_at,data_confidence from provider_limits where provider=$1 and account=$2",
    }).bind(&o.provider).bind(&o.account).fetch_optional(&mut *conn).await?;
    let (used, reset, seen, stored_confidence) =
        current.unwrap_or((None, None, None, DataConfidence::Exact.as_str().into()));
    let stored_confidence = DataConfidence::from_stored(&stored_confidence);
    let absent_at: Option<DateTime<Utc>> = if o.window == Window::FiveHour {
        sqlx::query_scalar(
            "select five_hour_absent_at from provider_limits where provider=$1 and account=$2",
        )
        .bind(&o.provider)
        .bind(&o.account)
        .fetch_one(&mut *conn)
        .await?
    } else {
        None
    };
    // Отметка из будущего (старая версия или сдвинутые часы) не должна отбрасывать
    // верные показания до тех пор, пока реальное время её не догонит.
    let future = now + FUTURE_TOLERANCE;
    let newer = mapped
        && seen
            .filter(|seen| *seen <= future)
            .is_none_or(|seen| seen < observed_at)
        && absent_at
            .filter(|absent| *absent <= future)
            .is_none_or(|absent| absent < observed_at);
    if newer {
        let exact_kimi_poll = o.provider == "kimi"
            && o.source == ObservationSource::Poll
            && o.data_confidence == DataConfidence::Exact;
        let selection_changed = o.provider == "kimi"
            && kimi_exhaustion_selection_changes_in_tx(
                conn,
                &o.account,
                o.window,
                (used, reset),
                (Some(i32::from(o.used_permille)), o.resets_at),
            )
            .await?;
        let mut update = sqlx::query(match o.window {
            Window::Weekly => "update provider_limits set weekly_used_permille=$2,weekly_resets_at=$3,weekly_observed_at=$4,data_confidence=$5,updated_at=$6 where provider=$1 and account=$7",
            Window::FiveHour => "update provider_limits set five_hour_used_permille=$2,five_hour_resets_at=$3,five_hour_observed_at=$4,five_hour_absent_at=null,data_confidence=$5,updated_at=$6,
                kimi_five_hour_exact_poll_written_at=case when $8 then clock_timestamp() end,
                kimi_exhaustion_selection_changed_at=case when $9 then clock_timestamp() else kimi_exhaustion_selection_changed_at end where provider=$1 and account=$7",
            Window::Monthly => "update provider_limits set monthly_used_permille=$2,monthly_resets_at=$3,monthly_observed_at=$4,data_confidence=$5,updated_at=$6,
                kimi_monthly_exact_poll_written_at=case when $8 then clock_timestamp() end,
                kimi_exhaustion_selection_changed_at=case when $9 then clock_timestamp() else kimi_exhaustion_selection_changed_at end where provider=$1 and account=$7",
            Window::WeeklyFable => "update provider_limits set weekly_fable_used_permille=$2,weekly_fable_resets_at=$3,weekly_fable_observed_at=$4,data_confidence=$5,updated_at=$6 where provider=$1 and account=$7",
        })
        .bind(&o.provider)
        .bind(i32::from(o.used_permille))
        .bind(o.resets_at)
        .bind(observed_at)
        .bind(o.data_confidence.as_str())
        .bind(now)
        .bind(&o.account);
        if matches!(o.window, Window::FiveHour | Window::Monthly) {
            update = update.bind(exact_kimi_poll).bind(selection_changed);
        }
        update.execute(&mut *conn).await?;
    }
    if newer && o.window == Window::Weekly {
        // Узкая синхронизация с решением о недельном резерве: per-pair advisory
        // берётся после строки пары и до чтения порогов, поэтому первое
        // наблюдение отсутствующей пары не прочитает старый порог после
        // фиксации новых настроек. Пакетные пути уже взяли его до очередей;
        // под очередью дрейф сопоставления повторяет пакет без ожидания.
        match weekly_mode {
            WeeklyAdvisoryMode::Blocking => {
                lock_limit_pair_advisory_in_tx(conn, owner_id, &o.provider, &o.account).await?;
            }
            WeeklyAdvisoryMode::Prelocked => {
                if !try_lock_limit_pair_advisory_in_tx(conn, owner_id, &o.provider, &o.account)
                    .await?
                {
                    return Err(sqlx::Error::Protocol(WEEKLY_ADVISORY_BUSY.to_owned()));
                }
            }
        }
        weekly_stage(conn, owner_id, o, observed_at, now, config).await?;
    }
    // Свежее показание сперва попадает в `provider_limits`, поэтому условие будильника
    // оценивается уже по новой строке. Строка провайдера заперта выше: порядок блокировок
    // «провайдер → будильники» соблюдён.
    if newer {
        crate::session_tools::alarms::evaluate_limit_in_tx(
            conn,
            &o.provider,
            &o.account,
            o.window,
            now,
            correlation_id,
        )
        .await?;
    }
    // Возвращение окна после отметки об отсутствии и смена точности клиентам тоже нужны.
    let changed = used != Some(i32::from(o.used_permille))
        || reset != o.resets_at
        || absent_at.is_some()
        || stored_confidence != o.data_confidence;
    Ok(Recorded {
        snapshot_stored: store,
        provider_changed: newer && changed,
        refreshed: newer
            && !changed
            && seen.is_some_and(|seen| observed_at - seen >= REFRESH_EVENT_GAP),
        stale: !newer,
    })
}
/// Стадия наблюдения недельного резерва; сами удержания ставит задание `limit_rule`.
async fn weekly_stage(
    conn: &mut PgConnection,
    owner_id: Uuid,
    o: &Observation,
    observed_at: DateTime<Utc>,
    now: DateTime<Utc>,
    config: &LimitsConfig,
) -> Result<(), sqlx::Error> {
    if let Some(subscription) = subscription_registry::by_id(&o.provider)
        && !subscription.windows.contains(&Window::Weekly)
    {
        // Kimi не получает вымышленное недельное окно или резерв.
        return Ok(());
    }
    let settings = crate::limit_settings::effective(conn, owner_id, config).await?;
    let Some(threshold) = settings.reserve_threshold_permille() else {
        // Резерв выключен: действующий флаг снимет задание правила, новых не ставим.
        return Ok(());
    };
    let (active, mut reserve_resets, mut low_count, mut low_at): (
        bool,
        Option<DateTime<Utc>>,
        i16,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as("select weekly_reserve_active,weekly_reserve_resets_at,weekly_low_count,weekly_low_at from provider_limits where provider=$1 and account=$2")
        .bind(&o.provider)
        .bind(&o.account)
        .fetch_one(&mut *conn)
        .await?;
    let exit = threshold - i32::from(config.reserve_exit_hysteresis_permille);
    let used = i32::from(o.used_permille);
    let interval = chrono::Duration::from_std(config.snapshot_min_interval)
        .map_err(|_| sqlx::Error::InvalidArgument("snapshot interval overflow".into()))?;
    let entered = !active && used >= threshold;
    if entered {
        reserve_resets = o.resets_at;
        (low_count, low_at) = (0, None);
    } else if active {
        reserve_resets = reserve_resets.or(o.resets_at);
        if used > exit {
            (low_count, low_at) = (0, None);
        } else if low_count == 0 {
            (low_count, low_at) = (1, Some(observed_at));
        } else if low_at.is_none_or(|at| observed_at - at >= interval) {
            (low_count, low_at) = (low_count.saturating_add(1), Some(observed_at));
        }
    } else {
        (low_count, low_at) = (0, None);
    }
    let active = active || entered;
    sqlx::query("update provider_limits set weekly_reserve_active=$2,weekly_reserve_resets_at=$3,weekly_low_count=$4,weekly_low_at=$5 where provider=$1 and account=$6 and (weekly_reserve_active,weekly_reserve_resets_at,weekly_low_count,weekly_low_at) is distinct from ($2,$3,$4,$5)")
        .bind(&o.provider).bind(active).bind(if active { reserve_resets } else { None }).bind(low_count).bind(low_at).bind(&o.account)
        .execute(&mut *conn).await?;
    if !active {
        return Ok(());
    }
    // Вставляет только держатель строки пары, поэтому проверка без ожидания чужих транзакций.
    // Для `owner` нагрузка прежняя, без ключа `account`.
    sqlx::query("insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload) select $1,'limit_rule',m.owner_id,null,$3,case when $5='owner' then jsonb_build_object('provider',$4::text) else jsonb_build_object('provider',$4::text,'account',$5::text) end from machines m where m.id=$2 and not exists(select 1 from scheduled_jobs where kind='limit_rule' and state='pending' and payload->>'provider'=$4 and coalesce(payload->>'account','owner')=$5) on conflict do nothing")
        .bind(Uuid::now_v7()).bind(o.machine_id).bind(now).bind(&o.provider).bind(&o.account)
        .execute(&mut *conn).await?;
    Ok(())
}
pub(crate) async fn emit_changed(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
    window: Window,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    // Пара, которой не предлагает ни одна машина владельца, клиентам не показывается.
    if !offered_accounts(&mut *conn, owner_id)
        .await?
        .iter()
        .any(|(p, a)| p == provider && a == account)
    {
        return Ok(());
    }
    let states = current_for(conn, Some((provider, account))).await?;
    if let Some(p) = states.into_iter().next() {
        let state = match window {
            Window::Weekly => p.weekly,
            Window::FiveHour => p.five_hour,
            Window::Monthly => p.monthly,
            Window::WeeklyFable => p.weekly_fable,
        };
        let wire = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let reserve = p.weekly_reserve_resets_at.map(wire);
        // Дата конца входа меняется без смены окна: её несёт каждое событие лимитов.
        let credential = credential_expires_at(&mut *conn, owner_id, provider, account)
            .await?
            .map(wire);
        // Сбросы меняются без смены окна: их несёт каждое событие лимитов.
        let credits = credits(&mut *conn, owner_id, provider, account)
            .await
            .and_then(|credits| {
                serde_json::to_value(credits).map_err(|error| sqlx::Error::Encode(Box::new(error)))
            })?;
        // Вход и сбросы по машинам: у каждой машины они свои и не сливаются в одну дату.
        let machine_credentials = serde_json::to_value(
            machine_credentials(&mut *conn, owner_id, provider, account).await?,
        )
        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        let machine_credits =
            serde_json::to_value(machine_credits(&mut *conn, owner_id, provider, account).await?)
                .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        // Тариф меняется без смены окна: его несёт каждое событие лимитов.
        let plan = p.plan;
        let forecast = state
            .as_ref()
            .and_then(|s| s.forecast.as_ref())
            .and_then(|f| {
                serde_json::to_value(crate::http::limits::ForecastView::from(f.clone())).ok()
            });
        // Отсутствующее окно уходит клиентам событием без значения: `used_permille` и `resets_at` равны null.
        let payload = match (state, p.five_hour_absent_at) {
            (Some(s), _) => Some(
                json!({"provider":provider,"account":account,"window":window,"used_permille":s.used_permille,"resets_at":s.resets_at.map(wire),"observed_at":wire(s.observed_at),"weekly_reserve_active":p.weekly_reserve_active,"weekly_reserve_resets_at":reserve,"data_confidence":p.data_confidence.as_str(),"forecast":forecast,"credential_expires_at":credential,"credits":credits,"machine_credentials":machine_credentials,"machine_credits":machine_credits,"plan":plan}),
            ),
            (None, Some(absent)) if window == Window::FiveHour => Some(
                json!({"provider":provider,"account":account,"window":window,"used_permille":null,"resets_at":null,"observed_at":wire(absent),"weekly_reserve_active":p.weekly_reserve_active,"weekly_reserve_resets_at":reserve,"data_confidence":p.data_confidence.as_str(),"forecast":forecast,"credential_expires_at":credential,"credits":credits,"machine_credentials":machine_credentials,"machine_credits":machine_credits,"plan":plan}),
            ),
            _ => None,
        };
        if let Some(payload) = payload {
            events::append(
                conn,
                NewEvent {
                    scope: Scope::Conversations { owner_id },
                    kind: "limits_changed",
                    conversation_id: None,
                    execution_id: None,
                    payload,
                    correlation_id,
                },
            )
            .await?;
        }
    }
    Ok(())
}
/// Адресный сигнал перечитать пару через `GET /api/v1/limits?provider=...&account=...`.
/// Старые события `limits_changed` остаются для прежних клиентов без изменений.
pub(crate) async fn emit_pair_invalidated(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    if !canterlot_proto::limits::valid_account(account) {
        return Ok(());
    }
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversations { owner_id },
            kind: "limits_pair_invalidated",
            conversation_id: None,
            execution_id: None,
            payload: json!({"provider": "opencode", "account": account}),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

pub(crate) enum PollPublication {
    Refresh,
    NamedTransition,
}

/// Записать успешный прямой снимок в проекцию и историю и провести его через
/// действующую политику: недельный резерв/правило, будильники сброса и событие
/// лимитов. Вызывающий держит замок пары и строку состояния опроса.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn project_published_poll_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    snapshot: &crate::go_usage::PublishedSnapshot,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    publication: PollPublication,
) -> Result<(), sqlx::Error> {
    let provider = "opencode";
    type PreviousRow = (
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    );
    let previous: Option<PreviousRow> = sqlx::query_as(
        "select five_hour_used_permille, five_hour_resets_at, five_hour_observed_at,
                weekly_used_permille, weekly_resets_at, weekly_observed_at,
                monthly_used_permille, monthly_resets_at, monthly_observed_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((
        old_five_used,
        old_five_reset,
        old_five_observed,
        old_weekly_used,
        old_weekly_reset,
        old_weekly_observed,
        old_monthly_used,
        old_monthly_reset,
        old_monthly_observed,
    )) = previous
    else {
        return Err(sqlx::Error::Protocol("poll pair projection missing".into()));
    };
    let updated = sqlx::query(
        "update provider_limits
            set five_hour_used_permille=$3, five_hour_resets_at=$4, five_hour_observed_at=$5,
                weekly_used_permille=$6, weekly_resets_at=$7, weekly_observed_at=$8,
                monthly_used_permille=$9, monthly_resets_at=$10, monthly_observed_at=$11,
                five_hour_absent_at=null, data_confidence='exact', updated_at=$12
          where provider=$1 and account=$2",
    )
    .bind(provider)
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
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(sqlx::Error::Protocol("poll pair projection missing".into()));
    }
    for (window_kind, window) in [
        ("five_hour", &snapshot.rolling),
        ("weekly", &snapshot.weekly),
        ("monthly", &snapshot.monthly),
    ] {
        sqlx::query(
            "insert into limit_snapshots(
               provider, window_kind, used_permille, resets_at, observed_at, received_at,
               source, machine_id, execution_id, account
             ) values($1, $2, $3, $4, $5, $6, 'poll', $7, null, $8)",
        )
        .bind(provider)
        .bind(window_kind)
        .bind(i32::from(window.percent) * 10)
        .bind(window.resets_at)
        .bind(snapshot.worker_fetched_at)
        .bind(now)
        .bind(snapshot.machine_id)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    }
    let weekly_observation = Observation {
        provider: provider.to_owned(),
        account: account.to_owned(),
        window: Window::Weekly,
        used_permille: u16::from(snapshot.weekly.percent) * 10,
        resets_at: Some(snapshot.weekly.resets_at),
        observed_at: snapshot.worker_fetched_at,
        source: ObservationSource::Poll,
        data_confidence: DataConfidence::Exact,
        machine_id: snapshot.machine_id,
        execution_id: None,
    };
    weekly_stage(
        conn,
        owner_id,
        &weekly_observation,
        snapshot.worker_fetched_at,
        now,
        config,
    )
    .await?;
    for window in [Window::FiveHour, Window::Weekly, Window::Monthly] {
        crate::session_tools::alarms::evaluate_limit_in_tx(
            conn,
            provider,
            account,
            window,
            now,
            correlation_id,
        )
        .await?;
    }
    let changed = |old_used: Option<i32>,
                   old_reset: Option<DateTime<Utc>>,
                   old_observed: Option<DateTime<Utc>>,
                   new_percent: u8,
                   new_reset: DateTime<Utc>| {
        old_used != Some(i32::from(new_percent) * 10)
            || old_reset != Some(new_reset)
            || old_observed.is_none_or(|at| snapshot.worker_fetched_at - at >= REFRESH_EVENT_GAP)
    };
    let windows = [
        (
            Window::FiveHour,
            changed(
                old_five_used,
                old_five_reset,
                old_five_observed,
                snapshot.rolling.percent,
                snapshot.rolling.resets_at,
            ),
        ),
        (
            Window::Weekly,
            changed(
                old_weekly_used,
                old_weekly_reset,
                old_weekly_observed,
                snapshot.weekly.percent,
                snapshot.weekly.resets_at,
            ),
        ),
        (
            Window::Monthly,
            changed(
                old_monthly_used,
                old_monthly_reset,
                old_monthly_observed,
                snapshot.monthly.percent,
                snapshot.monthly.resets_at,
            ),
        ),
    ];
    // При смене режима клиент должен перечитать пару до применения чисел.
    // Счётчик событий берём после записи проекции и обработки будильников.
    if matches!(publication, PollPublication::NamedTransition) {
        emit_pair_invalidated(conn, owner_id, account, correlation_id).await?;
    }
    for (window, changed) in windows {
        if changed {
            emit_changed(conn, owner_id, provider, account, window, correlation_id).await?;
        }
    }
    Ok(())
}

async fn kimi_exhaustion_selection_changes_in_tx(
    conn: &mut PgConnection,
    account: &str,
    window: Window,
    previous: (Option<i32>, Option<DateTime<Utc>>),
    next: (Option<i32>, Option<DateTime<Utc>>),
) -> Result<bool, sqlx::Error> {
    // Неизвестный срок исчерпанного окна нельзя обойти сроком другого окна.
    let rank = |(used, reset): (Option<i32>, Option<DateTime<Utc>>)| {
        used.filter(|used| *used >= 1000)
            .map(|_| reset.unwrap_or(DateTime::<Utc>::MAX_UTC))
    };
    let before = rank(previous);
    let after = rank(next);
    if before == after {
        return Ok(false);
    }
    let other = match window {
        Window::FiveHour => {
            "select monthly_used_permille,monthly_resets_at from provider_limits where provider='kimi' and account=$1"
        }
        Window::Monthly => {
            "select five_hour_used_permille,five_hour_resets_at from provider_limits where provider='kimi' and account=$1"
        }
        Window::Weekly | Window::WeeklyFable => return Ok(false),
    };
    let other = sqlx::query_as(other).bind(account).fetch_one(conn).await?;
    Ok(before.max(after) >= rank(other))
}

/// Записывает, что у провайдера нет пятичасового окна. Возвращает `true`, если клиентам нужно событие.
/// История снимков не трогается; показание окна, наблюдённое позже, снимает отметку.
pub async fn record_absence_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
    window: Window,
    observed_at: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    if window != Window::FiveHour
        || !has_readings(provider)
        || !canterlot_proto::limits::valid_account(account)
    {
        return Err(sqlx::Error::InvalidArgument("invalid limit absence".into()));
    }
    let observed_at = DateTime::from_timestamp_micros(observed_at.timestamp_micros())
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid observation time".into()))?;
    let observed_at = clamp_to_now(observed_at, Utc::now());
    lock_provider(conn, provider, account).await?;
    if crate::quota_lifecycle::is_named_pair_in_tx(&mut *conn, owner_id, provider, account).await? {
        return Ok(false);
    }
    #[derive(sqlx::FromRow)]
    struct FiveHourReading {
        five_hour_observed_at: Option<DateTime<Utc>>,
        five_hour_absent_at: Option<DateTime<Utc>>,
        five_hour_used_permille: Option<i32>,
        five_hour_resets_at: Option<DateTime<Utc>>,
    }
    let previous: FiveHourReading = sqlx::query_as(
        "select five_hour_observed_at,five_hour_absent_at,five_hour_used_permille,five_hour_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    // Более позднее показание окна сильнее устаревшего отчёта об отсутствии.
    // Отметка из будущего недействительна и не блокирует верный отчёт.
    let future = Utc::now() + FUTURE_TOLERANCE;
    if previous
        .five_hour_observed_at
        .filter(|seen| *seen <= future)
        .is_some_and(|seen| seen >= observed_at)
        || previous
            .five_hour_absent_at
            .filter(|at| *at <= future)
            .is_some_and(|at| at >= observed_at)
    {
        return Ok(false);
    }
    let selection_changed = provider == "kimi"
        && kimi_exhaustion_selection_changes_in_tx(
            conn,
            account,
            window,
            (
                previous.five_hour_used_permille,
                previous.five_hour_resets_at,
            ),
            (None, None),
        )
        .await?;
    sqlx::query("update provider_limits set five_hour_used_permille=null,five_hour_resets_at=null,five_hour_observed_at=null,five_hour_absent_at=$2,kimi_five_hour_exact_poll_written_at=null,kimi_exhaustion_selection_changed_at=case when $4 then clock_timestamp() else kimi_exhaustion_selection_changed_at end,updated_at=clock_timestamp() where provider=$1 and account=$3")
        .bind(provider)
        .bind(observed_at)
        .bind(account)
        .bind(selection_changed)
        .execute(&mut *conn)
        .await?;
    let first = previous.five_hour_absent_at.is_none();
    if first {
        emit_changed(conn, owner_id, provider, account, window, correlation_id).await?;
    }
    // Исчезнувшее окно — тоже признак сброса: условие будильника проверяется здесь.
    crate::session_tools::alarms::evaluate_limit_in_tx(
        conn,
        provider,
        account,
        window,
        observed_at,
        correlation_id,
    )
    .await?;
    Ok(first)
}
/// Совпадает ли учётная запись факта с текущей меткой харнесса разговора на его машине.
/// Харнесс без строки в каталоге машины ничего не оспаривает.
async fn account_is_current(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    account: &str,
) -> Result<bool, sqlx::Error> {
    let current: Option<String> = sqlx::query_scalar(
        "select h.account from conversations c join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness where c.id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    Ok(current.is_none_or(|current| current == account))
}
async fn stable_limit_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<crate::quota_identity::QuotaSnapshot, sqlx::Error> {
    for _ in 0..6 {
        if let Some(snapshot) =
            crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?
        {
            return Ok(snapshot);
        }
    }
    Err(sqlx::Error::Protocol(
        "quota snapshot changed while reading limit fact".into(),
    ))
}

fn quota_store_error(error: crate::quota_store::QuotaStoreError) -> sqlx::Error {
    match error {
        crate::quota_store::QuotaStoreError::Db(error) => error,
        other => sqlx::Error::Protocol(format!("quota store: {other}")),
    }
}

/// Факт `LimitReached` для команды с неизменяемым назначением: решение принимается
/// по замороженной паре и привязке, а не по текущей проекции или последней попытке.
#[allow(clippy::too_many_arguments)]
async fn on_assigned_limit_reached_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    run: &ExecutionRef,
    fact: &LimitReached,
    assignment: &crate::quota_store::DispatchAssignment,
    window: Window,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<LimitReachedEffect, sqlx::Error> {
    let fact_account = canterlot_proto::limits::account_or_owner(&fact.account);
    if assignment.owner_id != owner_id
        || assignment.conversation_id != run.conversation_id
        || assignment.machine_id != run.machine_id
        || assignment.execution_id != run.execution_id
    {
        tracing::info!(
            kind = "limit_reached_stale_assignment",
            "limit fact execution no longer matches its immutable dispatch assignment"
        );
        return Ok(LimitReachedEffect::Stale);
    }
    if assignment.physical_account.as_str() != fact_account {
        tracing::info!(
            kind = "limit_reached_stale_account",
            provider = fact.provider.as_str(),
            "limit fact physical account does not match its dispatch assignment"
        );
        return Ok(LimitReachedEffect::Stale);
    }
    if canterlot_proto::harness::provider_of(&assignment.harness) != Some(fact.provider.as_str()) {
        tracing::info!(
            kind = "limit_reached_stale_provider",
            provider = fact.provider.as_str(),
            "limit fact provider does not match its dispatch assignment"
        );
        return Ok(LimitReachedEffect::Stale);
    }
    if let Some(pair) = assignment.target.pair()
        && crate::quota_lifecycle::is_named_pair_in_tx(
            &mut *conn,
            owner_id,
            &pair.subscription,
            &pair.account,
        )
        .await?
    {
        return Ok(LimitReachedEffect::Stale);
    }
    let mut providers = std::collections::BTreeSet::new();
    providers.insert((fact.provider.clone(), fact_account.to_owned()));
    if let Some(pair) = assignment.target.pair() {
        providers.insert((pair.subscription.clone(), pair.account.clone()));
    }
    for (provider, account) in &providers {
        lock_provider(&mut *conn, provider, account).await?;
    }
    let snapshot = stable_limit_snapshot(&mut *conn, owner_id).await?;
    let resolved = crate::limits_exemption::resolve_command_from_snapshot(
        &snapshot,
        assignment.owner_id,
        assignment.machine_id,
        &assignment.harness,
        &assignment.sent_model,
        matches!(
            assignment.model_evidence,
            crate::quota_identity::ModelEvidence::PendingListed
        ),
    );
    let same_binding = resolved
        .binding()
        .is_some_and(|binding| binding == &assignment.binding);
    let same_target = match (&resolved.identity, &assignment.target) {
        (
            crate::quota_identity::QuotaIdentity::Subscription { pair, .. },
            crate::quota_identity::BindingTarget::Pair(target),
        ) => pair == target,
        (
            crate::quota_identity::QuotaIdentity::Outside { .. },
            crate::quota_identity::BindingTarget::Outside,
        ) => true,
        _ => false,
    };
    if !crate::quota_snapshot::snapshot_still_current_in_tx(&mut *conn, &snapshot).await? {
        tracing::info!(
            kind = "limit_reached_stale_snapshot",
            provider = fact.provider.as_str(),
            "snapshot changed while judging a late limit fact"
        );
        return Ok(LimitReachedEffect::Stale);
    }
    let legacy_pi_refusal = assignment.harness == "pi"
        && fact.model.is_empty()
        && matches!(window, Window::FiveHour | Window::Weekly | Window::Monthly)
        && assignment.target.pair().is_some();
    if !same_binding || !same_target {
        // Устаревшая привязка не может менять квоту. Текущий ход всё ещё может
        // остановить свой разговор, если отказ относится именно к его вводу.
        if legacy_pi_refusal && fact.resets_at_ms == 0 {
            return pause_legacy_pi_refusal_in_tx(conn, run, assignment, window, correlation_id)
                .await;
        }
        tracing::info!(
            kind = "limit_reached_stale_binding",
            provider = fact.provider.as_str(),
            "late limit fact no longer matches the current binding"
        );
        return Ok(LimitReachedEffect::Stale);
    }
    let fact_resets = timestamp(fact.resets_at_ms)?;
    let model = Some(fact.model.as_str()).filter(|model| !model.is_empty());
    let (crunch, harness): (bool, String) =
        sqlx::query_as("select crunch_enabled,harness from conversations where id=$1")
            .bind(run.conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    if let Some(model) = model {
        let scope = match assignment.target.pair() {
            Some(pair) => {
                crate::quota_lifecycle::free_tier_scope_in_tx(
                    conn,
                    owner_id,
                    &pair.subscription,
                    &pair.account,
                )
                .await?
            }
            None => crate::free_tier::LEGACY_ACCOUNT.to_owned(),
        };
        crate::free_tier::record_scoped_in_tx(
            conn,
            run.machine_id,
            &harness,
            model,
            &scope,
            fact_resets,
            now,
        )
        .await?;
    }
    let input_command = Uuid::parse_str(&fact.input_command_id).ok();
    let owner_stopped: bool = sqlx::query_scalar("select owner_stop_requested or (owner_stop_input_seq is not null and ($2::uuid is null or coalesce((select input_seq from inputs where command_id=$2 and conversation_id=$3),0)<=owner_stop_input_seq)) from executions where id=$1")
        .bind(run.execution_id).bind(input_command).bind(run.conversation_id).fetch_one(&mut *conn).await?;
    match &assignment.target {
        crate::quota_identity::BindingTarget::Outside => {
            let unmetered = true;
            if crunch {
                return crate::crunch::hold_quota_in_tx(
                    conn,
                    owner_id,
                    run,
                    fact,
                    unmetered,
                    config,
                    now,
                    correlation_id,
                )
                .await;
            }
            let mut queue: LockedQueue = sqlx::query_as("select q.* from queue_state q join conversations c on c.id=q.conversation_id join executions e on e.conversation_id=c.id where e.id=$1 and c.id=$2 and c.machine_id=$3 for update of q")
                .bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_one(&mut *conn).await?;
            let pending = !owner_stopped && !queue.pause_reasons.0.contains(&PauseReason::UserStop);
            if pending && queue.pause_reasons.0.iter().any(|reason| {
                matches!(reason, PauseReason::LimitReached { provider, account: stored_account, window: stored, model: stored_model, .. }
                    if provider.as_deref() == Some(fact.provider.as_str()) && stored_account.as_str() == fact_account && stored.as_deref() == Some(window.as_str())
                        && stored_model.as_deref() == model)
            }) {
                return Ok(LimitReachedEffect::Paused);
            }
            queue.pause_reasons.0.push(PauseReason::LimitReached {
                provider: Some(fact.provider.clone()),
                account: fact_account.to_owned(),
                window: Some(window.as_str().into()),
                resets_at: fact_resets,
                unmetered,
                model: model.map(str::to_owned),
            });
            let slot = queue.slot()?;
            queue
                .save(conn, &slot, Some(run.execution_id), correlation_id)
                .await?;
            limit_reached_event(
                conn,
                run,
                &fact.provider,
                window,
                fact_resets,
                model,
                correlation_id,
            )
            .await?;
            Ok(LimitReachedEffect::Paused)
        }
        crate::quota_identity::BindingTarget::Pair(pair) => {
            let (window, fact_resets) = if legacy_pi_refusal {
                let supported = crate::subscription_registry::by_id(&pair.subscription)
                    .is_some_and(|subscription| subscription.windows.contains(&window));
                let mut timing = fact_resets
                    .filter(|at| supported && *at > now)
                    .map(|at| (window, at));
                // Ручное правило может подтвердить свою пару Kimi, но другая группа
                // моделей не приобретает право на её срок через правило квоты.
                if timing.is_none()
                    && supported
                    && crate::quota_identity::native_direct_subscription(
                        &assignment.harness,
                        &assignment.group,
                    ) == Some("kimi")
                    && pair.subscription == "kimi"
                    && pair.account == assignment.physical_account
                {
                    timing = confirmed_kimi_refusal_reset_in_tx(
                        conn, assignment, pair, window, config, now,
                    )
                    .await?;
                }
                let Some((verified_window, reset)) = timing else {
                    return pause_legacy_pi_refusal_in_tx(
                        conn,
                        run,
                        assignment,
                        window,
                        correlation_id,
                    )
                    .await;
                };
                (verified_window, Some(reset))
            } else {
                (window, fact_resets)
            };
            return apply_pair_limit_reached_in_tx(
                conn,
                owner_id,
                run,
                pair,
                window,
                fact_resets,
                model,
                &fact.input_command_id,
                Some(assignment.binding.clone()),
                false,
                config,
                now,
                correlation_id,
            )
            .await;
        }
    }
}

/// В журнале нет времени отказа. Замороженное назначение даёт более ранний
/// рубеж: и показание, и его получение хабом должны предшествовать выдаче.
async fn confirmed_kimi_refusal_reset_in_tx(
    conn: &mut PgConnection,
    assignment: &crate::quota_store::DispatchAssignment,
    pair: &QuotaPair,
    window: Window,
    config: &LimitsConfig,
    now: DateTime<Utc>,
) -> Result<Option<(Window, DateTime<Utc>)>, sqlx::Error> {
    let stale_after = chrono::TimeDelta::from_std(config.stale_after)
        .map_err(|_| sqlx::Error::InvalidArgument("limit observation age overflow".into()))?;
    // Сначала выбираем управляющее окно, иначе чужая подтверждённая дата
    // скроет исчерпанное окно без доказательства. Смена приоритета после
    // выдачи не позволяет восстановить состояние на момент отказа.
    let timing: Option<(String, DateTime<Utc>)> = sqlx::query_as(
        "select w.kind, w.resets_at
         from quota_dispatch_assignments d
         join provider_limits p on p.provider=$3 and p.account=$4
         cross join lateral (
             select candidate.kind, candidate.resets_at, candidate.observed_at, candidate.written_at
             from (values
                 ('five_hour', p.five_hour_used_permille, p.five_hour_resets_at, p.five_hour_observed_at,
                  p.kimi_five_hour_exact_poll_written_at),
                 ('monthly', p.monthly_used_permille, p.monthly_resets_at, p.monthly_observed_at,
                  p.kimi_monthly_exact_poll_written_at)
             ) candidate(kind, used_permille, resets_at, observed_at, written_at)
             where (candidate.used_permille >= 1000 and
                    (candidate.resets_at is null or candidate.resets_at > d.created_at))
                or (candidate.kind=$5 and candidate.resets_at > d.created_at)
             order by coalesce(candidate.used_permille >= 1000, false) desc,
                      candidate.resets_at desc nulls first, (candidate.kind=$5) desc
             limit 1
         ) w
         where d.command_id=$1 and d.dispatch_attempt=$2
           and (p.kimi_exhaustion_selection_changed_at is null
                or p.kimi_exhaustion_selection_changed_at < d.created_at)
           and w.written_at < d.created_at
           and w.resets_at>$6 and w.observed_at between $7 and w.written_at",
    )
    .bind(assignment.command_id)
    .bind(assignment.dispatch_attempt)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .bind(window.as_str())
    .bind(now)
    .bind(now - stale_after)
    .fetch_optional(conn)
    .await?;
    Ok(timing.map(|(kind, reset)| {
        let window = if kind == "monthly" {
            Window::Monthly
        } else {
            Window::FiveHour
        };
        (window, reset)
    }))
}

async fn pause_legacy_pi_refusal_in_tx(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    assignment: &crate::quota_store::DispatchAssignment,
    window: Window,
    correlation_id: Uuid,
) -> Result<LimitReachedEffect, sqlx::Error> {
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(run.conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let slot = queue.slot()?;
    let input_id = match slot {
        crate::model::RunSlot::Running { input_id } => input_id,
        crate::model::RunSlot::Dispatching { input_id, attempt }
            if attempt == assignment.dispatch_attempt =>
        {
            input_id
        }
        _ => return Ok(LimitReachedEffect::Stale),
    };
    let current: bool = sqlx::query_scalar(
        "select exists(
           select 1 from commands c join inputs i on i.command_id=c.id
             join executions e on e.id=c.execution_id
            where c.id=$1 and c.dispatch_attempt=$2 and c.dispatch_claimed_at is not null
              and i.id=$3 and i.conversation_id=$4
              and e.id=$5 and e.generation=$6 and e.state='running'
         )",
    )
    .bind(assignment.command_id)
    .bind(assignment.dispatch_attempt)
    .bind(input_id)
    .bind(run.conversation_id)
    .bind(run.execution_id)
    .bind(assignment.execution_generation)
    .fetch_one(&mut *conn)
    .await?;
    if !current || crate::rewinds::fenced(&mut *conn, run.execution_id).await? {
        return Ok(LimitReachedEffect::Stale);
    }
    let account = canterlot_proto::limits::OWNER_ACCOUNT;
    // Отказ останавливает один разговор. У общего эпизода нет доказанного срока
    // для этого хода, а создавать бессрочный запрет для всей пары нельзя.
    let marker_inserted = crate::quota_lifecycle::record_manual_pi_pause_in_tx(
        &mut *conn,
        run.conversation_id,
        account,
        window,
        "",
    )
    .await?;
    let pause = PauseReason::LimitReached {
        provider: Some("pi".into()),
        account: account.into(),
        window: Some(window.as_str().into()),
        resets_at: None,
        unmetered: false,
        model: None,
    };
    if !queue.pause_reasons.0.contains(&pause) {
        queue.pause_reasons.0.push(pause);
        queue
            .save(conn, &slot, Some(run.execution_id), correlation_id)
            .await?;
    } else if marker_inserted {
        queue
            .publish_marker_change(conn, run.execution_id, correlation_id)
            .await?;
    }
    crate::crunch::clear_resume_in_tx(&mut *conn, run.conversation_id, None, correlation_id)
        .await?;
    limit_reached_event(conn, run, "pi", window, None, None, correlation_id).await?;
    Ok(LimitReachedEffect::Paused)
}

async fn model_confirmed_free_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    model: &str,
) -> Result<bool, sqlx::Error> {
    if model.ends_with("-free") {
        return Ok(true);
    }
    let listed: bool = sqlx::query_scalar(
        "select exists(
           select 1 from machine_harnesses h, jsonb_array_elements(h.models) m
            where h.machine_id=$1 and h.harness=$2
              and m->>'id'=$3 and m->>'free'='true')",
    )
    .bind(machine_id)
    .bind(harness)
    .bind(model)
    .fetch_one(&mut *conn)
    .await?;
    Ok(listed)
}

/// Общий платный путь пары для замороженного назначения и доверенной привязки
/// хода: эпизод отказа, удержание/пауза, событие и пробуждение.
#[allow(clippy::too_many_arguments)]
async fn apply_pair_limit_reached_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    run: &ExecutionRef,
    pair: &QuotaPair,
    window: Window,
    fact_resets: Option<DateTime<Utc>>,
    model: Option<&str>,
    input_command_id: &str,
    legacy_binding: Option<crate::quota_identity::BindingIdentity>,
    manual_pause: bool,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<LimitReachedEffect, sqlx::Error> {
    let projected_reset = if manual_pause {
        None
    } else {
        crate::crunch::pair_reset_in_tx(&mut *conn, pair, window, fact_resets, now).await?
    };
    let active: Option<(Uuid, Option<DateTime<Utc>>)> = if projected_reset.is_none() {
        sqlx::query_as(
            "select id, resets_at from quota_episodes
              where owner_id=$1 and subscription=$2 and account=$3
                and kind='quota' and window_kind=$4 and state='active'",
        )
        .bind(owner_id)
        .bind(&pair.subscription)
        .bind(&pair.account)
        .bind(window.as_str())
        .fetch_optional(&mut *conn)
        .await?
    } else {
        None
    };
    // У отказа Pi без срока нет временной метки для сверки с опросом. Срок
    // общего эпизода сохраняется для других чатов, но не попадает в эту паузу.
    let resets_at = if manual_pause {
        None
    } else {
        projected_reset.or(active.and_then(|(_, reset)| reset))
    };
    let episode = if manual_pause && active.is_some() {
        None
    } else {
        Some(
            crate::quota_store::ensure_active_episode_in_tx(
                &mut *conn,
                owner_id,
                pair,
                crate::quota_store::EpisodeKind::Quota,
                window,
                resets_at,
                now,
            )
            .await
            .map_err(quota_store_error)?,
        )
    };
    crate::quota_lifecycle::record_episode_refusal_in_tx(&mut *conn, owner_id, pair, window, now)
        .await?;
    let input_command = Uuid::parse_str(input_command_id).ok();
    if manual_pause {
        let command = input_command
            .ok_or_else(|| sqlx::Error::Protocol("invalid named Pi refusal command".into()))?;
        let episode_id = episode
            .as_ref()
            .map(|episode| episode.id)
            .or_else(|| active.map(|(id, _)| id));
        if let Some(episode_id) = episode_id {
            crate::quota_lifecycle::record_manual_pi_refusal_in_tx(
                &mut *conn,
                episode_id,
                command,
                episode.is_some(),
            )
            .await?;
        }
    } else if legacy_binding.is_none()
        && let Some(episode) = &episode
    {
        crate::quota_lifecycle::detach_manual_pi_episode_in_tx(&mut *conn, episode.id).await?;
    }
    let (crunch, _harness): (bool, String) =
        sqlx::query_as("select crunch_enabled,harness from conversations where id=$1")
            .bind(run.conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let owner_stopped: bool = sqlx::query_scalar("select owner_stop_requested or (owner_stop_input_seq is not null and ($2::uuid is null or coalesce((select input_seq from inputs where command_id=$2 and conversation_id=$3),0)<=owner_stop_input_seq)) from executions where id=$1")
        .bind(run.execution_id).bind(input_command).bind(run.conversation_id).fetch_one(&mut *conn).await?;
    if crunch && !manual_pause {
        let context = legacy_binding.zip(episode).map(|(binding, episode)| {
            crate::crunch::QuotaEpisodeBinding {
                pair: pair.clone(),
                binding,
                episode_id: episode.id,
                episode_kind: crate::quota_store::EpisodeKind::Quota,
                window,
            }
        });
        let effect = crate::crunch::hold_quota_assigned_in_tx(
            conn,
            owner_id,
            run,
            &pair.subscription,
            &pair.account,
            window,
            resets_at,
            owner_stopped,
            false,
            config,
            now,
            correlation_id,
            context,
        )
        .await?;
        limit_reached_event(
            conn,
            run,
            &pair.subscription,
            window,
            resets_at,
            model,
            correlation_id,
        )
        .await?;
        return Ok(effect);
    }
    let mut queue: LockedQueue = sqlx::query_as("select q.* from queue_state q join conversations c on c.id=q.conversation_id join executions e on e.conversation_id=c.id where e.id=$1 and c.id=$2 and c.machine_id=$3 for update of q")
        .bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_one(&mut *conn).await?;
    let _ = owner_stopped;
    if !manual_pause {
        let one_shot_pending: bool = sqlx::query_scalar(
            "select exists(select 1 from scheduled_jobs where conversation_id=$1 and kind='wake'
           and state='pending' and payload->>'one_shot'='true'
           and payload->>'provider'=$2 and payload->>'window'=$3
           and coalesce(payload->>'account','owner')=$4)",
        )
        .bind(run.conversation_id)
        .bind(&pair.subscription)
        .bind(window.as_str())
        .bind(&pair.account)
        .fetch_one(&mut *conn)
        .await?;
        if one_shot_pending {
            return Ok(LimitReachedEffect::Paused);
        }
    }
    let marker_inserted = if manual_pause && let Some(model) = model {
        crate::quota_lifecycle::record_manual_pi_pause_in_tx(
            &mut *conn,
            run.conversation_id,
            &pair.account,
            window,
            model,
        )
        .await?
    } else {
        false
    };
    let existing = queue.pause_reasons.0.iter_mut().find(|reason| {
        matches!(reason, PauseReason::LimitReached { provider, account: stored_account, window: stored, model: stored_model, unmetered, .. }
            if provider.as_deref() == Some(pair.subscription.as_str()) && stored_account == &pair.account && stored.as_deref() == Some(window.as_str())
                && stored_model.as_deref() == model && (!manual_pause || !*unmetered))
    });
    let pause = PauseReason::LimitReached {
        provider: Some(pair.subscription.clone()),
        account: pair.account.clone(),
        window: Some(window.as_str().into()),
        resets_at,
        unmetered: false,
        model: model.map(str::to_owned),
    };
    if let Some(existing) = existing {
        // Отказ без срока заменяет прежнюю паузу с тем же основанием.
        if !manual_pause || *existing == pause {
            if marker_inserted {
                queue
                    .publish_marker_change(conn, run.execution_id, correlation_id)
                    .await?;
            }
            return Ok(LimitReachedEffect::Paused);
        }
        *existing = pause;
    } else {
        queue.pause_reasons.0.push(pause);
    }
    let slot = queue.slot()?;
    queue
        .save(conn, &slot, Some(run.execution_id), correlation_id)
        .await?;
    limit_reached_event(
        conn,
        run,
        &pair.subscription,
        window,
        resets_at,
        model,
        correlation_id,
    )
    .await?;
    Ok(LimitReachedEffect::Paused)
}

pub(crate) struct NamedRefusalEffect {
    pub poll_requested: bool,
}

/// Отказ именованной пары по доверенной привязке хода. Бесплатность
/// классифицируется первой и не открывает платный эпизод. Для терминального
/// отказа Pi модель подтверждает команда. Платный отказ сохраняет спрос на
/// прямой опрос в той же транзакции.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn on_named_limit_reached_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    run: &ExecutionRef,
    authority: &crate::quota_turns::TurnAuthority,
    fact: &LimitReached,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<NamedRefusalEffect, sqlx::Error> {
    let window = Window::from_proto(fact.window)?;
    let pair = authority.binding.pair.clone();
    let harness = authority.binding.harness.clone();
    if canterlot_proto::harness::provider_of(&harness) != Some(fact.provider.as_str())
        || authority.binding.owner_id != owner_id
        || authority.binding.conversation_id != run.conversation_id
        || authority.execution_id != run.execution_id
    {
        return Ok(NamedRefusalEffect {
            poll_requested: false,
        });
    }
    let fact_resets = timestamp(fact.resets_at_ms)?;
    let fact_model = Some(fact.model.as_str()).filter(|model| !model.is_empty());
    if let (Some(authoritative), Some(stated)) = (authority.model.as_deref(), fact_model)
        && authoritative != stated
    {
        return Ok(NamedRefusalEffect {
            poll_requested: false,
        });
    }
    // Pi сообщает о терминальном отказе без модели и срока. Поле account
    // относится к настройкам Pi, а подписку и модель задаёт команда Go.
    let inferred_pi_model = if fact_model.is_none()
        && fact.resets_at_ms == 0
        && harness == "pi"
        && authority.binding.billing == crate::quota_turns::TurnBilling::Paid
    {
        authority.model.as_deref()
    } else {
        None
    };
    if inferred_pi_model.is_some() {
        let current_generation: i64 =
            sqlx::query_scalar("select max(generation) from executions where conversation_id=$1")
                .bind(run.conversation_id)
                .fetch_one(&mut *conn)
                .await?;
        if current_generation != authority.execution_generation {
            return Ok(NamedRefusalEffect {
                poll_requested: false,
            });
        }
    }
    let model = fact_model.or(inferred_pi_model);
    // Для модели из платного назначения тариф уже проверен при выдаче.
    let catalog_free = match fact_model {
        Some(model) => {
            model_confirmed_free_in_tx(&mut *conn, run.machine_id, &harness, model).await?
        }
        None => false,
    };
    let confirmed_free_model = if authority.binding.billing == crate::quota_turns::TurnBilling::Free
    {
        fact_model.or(authority.model.as_deref())
    } else if catalog_free {
        fact_model
    } else {
        None
    };
    if let Some(model) = confirmed_free_model {
        crate::free_tier::record_scoped_in_tx(
            &mut *conn,
            run.machine_id,
            &harness,
            model,
            &pair.account,
            fact_resets,
            now,
        )
        .await?;
        return Ok(NamedRefusalEffect {
            poll_requested: false,
        });
    }
    let paid_allowed = match (model, authority.model.as_deref()) {
        (Some(_), Some(_)) => true,
        (Some(_), None) => false,
        (None, _) => {
            authority.binding.billing != crate::quota_turns::TurnBilling::Free
                && fact.provider == pair.subscription
        }
    };
    if !paid_allowed {
        return Ok(NamedRefusalEffect {
            poll_requested: false,
        });
    }
    apply_pair_limit_reached_in_tx(
        conn,
        owner_id,
        run,
        &pair,
        window,
        fact_resets,
        model,
        &fact.input_command_id,
        authority.legacy_binding.clone(),
        inferred_pi_model.is_some(),
        config,
        now,
        correlation_id,
    )
    .await?;
    crate::go_usage::request_poll_with_interval_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        crate::go_usage::configured_floor(config),
        now,
    )
    .await?;
    Ok(NamedRefusalEffect {
        poll_requested: true,
    })
}

pub async fn on_limit_reached_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    run: &ExecutionRef,
    fact: &LimitReached,
    config: &LimitsConfig,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<LimitReachedEffect, sqlx::Error> {
    let window = Window::from_proto(fact.window)?;
    if !known_provider(&fact.provider) {
        return Err(sqlx::Error::InvalidArgument(
            "unknown limit provider".into(),
        ));
    }
    // Учётную запись называет воркер; факт без метки при чужой метке харнесса машины
    // сюда не доходит: его отбрасывает приём журнала.
    let account = canterlot_proto::limits::account_or_owner(&fact.account);
    if !canterlot_proto::limits::valid_account(account) {
        return Err(sqlx::Error::InvalidArgument("invalid limit account".into()));
    }
    if crate::quota_lifecycle::is_named_pair_in_tx(&mut *conn, owner_id, &fact.provider, account)
        .await?
    {
        return Ok(LimitReachedEffect::Stale);
    }
    if !fact.input_command_id.is_empty() {
        let command_id = Uuid::parse_str(&fact.input_command_id)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        match crate::quota_store::dispatch_assignment_for_command_in_tx(&mut *conn, command_id)
            .await?
        {
            crate::quota_store::CommandAssignment::Unique(assignment) => {
                return on_assigned_limit_reached_in_tx(
                    conn,
                    owner_id,
                    run,
                    fact,
                    &assignment,
                    window,
                    config,
                    now,
                    correlation_id,
                )
                .await;
            }
            crate::quota_store::CommandAssignment::Ambiguous => {
                tracing::info!(
                    kind = "limit_reached_ambiguous_attempt",
                    command_id = %command_id,
                    "limit fact without attempt is not attributed to any dispatch"
                );
                return Ok(LimitReachedEffect::Stale);
            }
            crate::quota_store::CommandAssignment::Missing => {}
        }
    }
    // Строка пары раньше очереди: общий порядок блокировок хаба.
    lock_provider(conn, &fact.provider, account).await?;
    // Под замком пары: факт чужой учётной записи (повтор журнала после смены метки) в очередь
    // разговора не попадает, ни удержанием, ни паузой.
    if !account_is_current(conn, run.conversation_id, account).await? {
        tracing::info!(
            kind = "limit_reached_stale_account",
            provider = fact.provider.as_str(),
            "limit fact of an account the harness no longer has is not applied to the queue"
        );
        return Ok(LimitReachedEffect::Stale);
    }
    let mut queue:LockedQueue=sqlx::query_as("select q.* from queue_state q join conversations c on c.id=q.conversation_id join executions e on e.conversation_id=c.id where e.id=$1 and c.id=$2 and c.machine_id=$3 for update of q").bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_one(&mut *conn).await?;
    let (crunch, harness): (bool, String) =
        sqlx::query_as("select crunch_enabled,harness from conversations where id=$1")
            .bind(run.conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    // Бесплатный лимит запоминается раньше любой ветки: маршрутизация не должна выбирать
    // бесплатные модели снова, даже если эту беседу ведёт «кранч» или пауза уже стоит.
    let model = Some(fact.model.as_str()).filter(|model| !model.is_empty());
    if let Some(model) = model {
        let scope =
            crate::quota_lifecycle::free_tier_scope_in_tx(conn, owner_id, &fact.provider, account)
                .await?;
        crate::free_tier::record_scoped_in_tx(
            conn,
            run.machine_id,
            &harness,
            model,
            &scope,
            timestamp(fact.resets_at_ms)?,
            now,
        )
        .await?;
    }
    // Модель без подписки не платит подписку харнесса: «кранч» не ждёт её сброса, и сессия
    // получает свою короткую паузу с повтором. Факт судится по модели хода, который его
    // сообщил: ожидающая смена ещё не вступила в силу и здесь не считается.
    let unmetered = crate::limits_exemption::confirmed_delivery_in_tx(conn, run.conversation_id)
        .await?
        .is_some_and(|delivery| delivery.exempt);
    if crunch {
        return crate::crunch::hold_quota_in_tx(
            conn,
            owner_id,
            run,
            fact,
            unmetered,
            config,
            now,
            correlation_id,
        )
        .await;
    }
    // Одноразовое продолжение уже держит это окно: повторный факт лимита не добавляет
    // вторую, обычную паузу под удержанием.
    let one_shot_pending: bool = sqlx::query_scalar(
        "select exists(select 1 from scheduled_jobs where conversation_id=$1 and kind='wake'
           and state='pending' and payload->>'one_shot'='true'
           and payload->>'provider'=$2 and payload->>'window'=$3
           and coalesce(payload->>'account','owner')=$4)",
    )
    .bind(run.conversation_id)
    .bind(&fact.provider)
    .bind(window.as_str())
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    if one_shot_pending {
        return Ok(LimitReachedEffect::Paused);
    }
    // Пока пауза по этому окну стоит, повторный факт ничего не добавляет.
    if queue.pause_reasons.0.iter().any(|reason| {
        matches!(reason, PauseReason::LimitReached { provider, account: stored_account, window: stored, model: stored_model, .. }
            if provider.as_deref() == Some(fact.provider.as_str()) && stored_account == account && stored.as_deref() == Some(window.as_str())
                && stored_model.as_deref() == model)
    }) {
        return Ok(LimitReachedEffect::Paused);
    }
    let resets_at = match timestamp(fact.resets_at_ms)? {
        Some(at) => Some(at),
        None => {
            crate::crunch::subscription_reset_in_tx(conn, run.conversation_id, account, window, now)
                .await?
        }
    };
    queue.pause_reasons.0.push(PauseReason::LimitReached {
        provider: Some(fact.provider.clone()),
        account: account.to_owned(),
        window: Some(window.as_str().into()),
        resets_at,
        unmetered,
        model: model.map(str::to_owned),
    });
    let slot = queue.slot()?;
    queue
        .save(conn, &slot, Some(run.execution_id), correlation_id)
        .await?;
    limit_reached_event(
        conn,
        run,
        &fact.provider,
        window,
        resets_at,
        model,
        correlation_id,
    )
    .await?;
    Ok(LimitReachedEffect::Paused)
}
pub(crate) async fn limit_reached_event(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    provider: &str,
    window: Window,
    resets_at: Option<DateTime<Utc>>,
    model: Option<&str>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut payload = json!({"provider":provider,"window":window,"resets_at":resets_at.map(|at|at.to_rfc3339_opts(chrono::SecondsFormat::Millis,true))});
    if let Some(model) = model {
        payload["model"] = json!(model);
    }
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: run.conversation_id,
            },
            kind: "limit_reached",
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload,
            correlation_id,
        },
    )
    .await?;
    Ok(())
}
pub(crate) fn timestamp(ms: u64) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    if ms == 0 {
        return Ok(None);
    }
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map(Some)
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid limit timestamp".into()))
}
async fn window_state(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    prefix: &str,
    window: Window,
    row: &sqlx::postgres::PgRow,
    now: DateTime<Utc>,
) -> Result<Option<WindowState>, sqlx::Error> {
    let used: Option<i32> = row.try_get(format!("{prefix}_used_permille").as_str())?;
    let observed_at: Option<DateTime<Utc>> =
        row.try_get(format!("{prefix}_observed_at").as_str())?;
    let (Some(used), Some(observed_at)) = (used, observed_at) else {
        return Ok(None);
    };
    let used_permille =
        u16::try_from(used).map_err(|_| sqlx::Error::Protocol("invalid stored limit".into()))?;
    let resets_at: Option<DateTime<Utc>> = row.try_get(format!("{prefix}_resets_at").as_str())?;
    let current = crate::limits_forecast::Reading {
        used_permille,
        resets_at,
        observed_at,
    };
    let forecast =
        crate::limits_forecast::load(&mut *conn, provider, account, window, current, now).await?;
    Ok(Some(WindowState {
        used_permille,
        resets_at,
        observed_at,
        forecast,
        status: None,
    }))
}

pub async fn current(conn: &mut PgConnection) -> Result<Vec<ProviderLimits>, sqlx::Error> {
    current_for(conn, None).await
}

/// Состояние всех пар или одной. Строки идут по провайдеру, затем по учётной записи.
pub async fn current_for(
    conn: &mut PgConnection,
    only: Option<(&str, &str)>,
) -> Result<Vec<ProviderLimits>, sqlx::Error> {
    current_rows(conn, only, &[], Utc::now()).await
}

async fn current_rows(
    conn: &mut PgConnection,
    only: Option<(&str, &str)>,
    named_accounts: &[&str],
    now: DateTime<Utc>,
) -> Result<Vec<ProviderLimits>, sqlx::Error> {
    let rows = sqlx::query(
        "select * from provider_limits
          where ($1::text is null or (provider=$1 and account=$2))
          order by provider, account",
    )
    .bind(only.map(|(provider, _)| provider))
    .bind(only.map(|(_, account)| account))
    .fetch_all(&mut *conn)
    .await?;
    let statuses = crate::provider_status::load_all(&mut *conn, now).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let provider: String = row.try_get("provider")?;
        let account: String = row.try_get("account")?;
        // Публичный статус общий на провайдера, поэтому его получает каждая учётная запись.
        let status = statuses.get(&provider).cloned();
        let mut windows = [None, None, None, None];
        if provider != "opencode" || !named_accounts.contains(&account.as_str()) {
            for (state, window) in windows.iter_mut().zip([
                Window::Weekly,
                Window::FiveHour,
                Window::Monthly,
                Window::WeeklyFable,
            ]) {
                *state = window_state(conn, &provider, &account, window.as_str(), window, row, now)
                    .await?;
            }
        }
        let [weekly, five_hour, monthly, weekly_fable] = windows;
        out.push(ProviderLimits {
            weekly,
            five_hour,
            monthly,
            weekly_fable,
            plan: plan(&mut *conn, &provider, &account).await?,
            provider,
            account,
            weekly_reserve_active: row.try_get("weekly_reserve_active")?,
            weekly_reserve_resets_at: row.try_get("weekly_reserve_resets_at")?,
            five_hour_absent: row
                .try_get::<Option<DateTime<Utc>>, _>("five_hour_absent_at")?
                .is_some(),
            five_hour_absent_at: row.try_get("five_hour_absent_at")?,
            data_confidence: DataConfidence::from_stored(
                row.try_get::<Option<String>, _>("data_confidence")?
                    .as_deref()
                    .unwrap_or("exact"),
            ),
            credential_expires_at: None,
            credits: None,
            machine_credentials: Vec::new(),
            machine_credits: Vec::new(),
            status,
            direct: None,
            subscription: None,
        });
    }
    Ok(out)
}
async fn plan(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
) -> Result<Option<String>, sqlx::Error> {
    let raw: Option<String> =
        sqlx::query_scalar("select plan from provider_plans where provider=$1 and account=$2")
            .bind(provider)
            .bind(account)
            .fetch_optional(conn)
            .await?;
    Ok(raw.map(|raw| crate::subscription_registry::plan_label(provider, &raw)))
}

/// Наибольшая длина названия тарифа, знаков.
const MAX_PLAN_CHARS: usize = 48;

/// Название тарифа из отчёта без крайних пробелов; `None` — это не название. Воркер проверяет
/// то же самое, но хаб ему не доверяет: сюда не должны попасть почта или другие поля учётной
/// записи.
pub(crate) fn plan_name(raw: &str) -> Option<&str> {
    let name = raw.trim();
    let allowed = |c: char| c.is_alphanumeric() || " +.-_()".contains(c);
    (!name.is_empty() && name.chars().count() <= MAX_PLAN_CHARS && name.chars().all(allowed))
        .then_some(name)
}

/// Тариф пары: остаётся самое позднее наблюдение. Возвращает `true`, когда название сменилось
/// и клиентам нужно событие. Вызывающий держит блокировку строки пары (`lock_provider`).
pub(crate) async fn record_plan_in_tx(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    name: &str,
    observed_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let observed_at = DateTime::from_timestamp_micros(observed_at.timestamp_micros())
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid plan time".into()))?;
    let observed_at = clamp_to_now(observed_at, now);
    let previous: Option<String> =
        sqlx::query_scalar("select plan from provider_plans where provider=$1 and account=$2")
            .bind(provider)
            .bind(account)
            .fetch_optional(&mut *conn)
            .await?;
    let stored = sqlx::query(
        "insert into provider_plans(provider,account,plan,observed_at)
         values($1,$2,$3,$4)
         on conflict(provider,account) do update
           set plan=excluded.plan,observed_at=excluded.observed_at,updated_at=clock_timestamp()
           where provider_plans.observed_at < excluded.observed_at",
    )
    .bind(provider)
    .bind(account)
    .bind(name)
    .bind(observed_at)
    .execute(conn)
    .await?
    .rows_affected();
    Ok(stored > 0 && previous.as_deref() != Some(name))
}

/// Пара (провайдер, учётная запись), которую предлагает машина.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Offering {
    pub provider: String,
    pub account: String,
    pub machine_id: Uuid,
}

/// Что предлагают машины: провайдер каждого харнесса и подписка без своего харнесса, чьи модели
/// есть в его каталоге (`subscription_of`), всё под учётной записью харнесса. Единственное место этого правила:
/// показ, события, снимки, опрос и история берут пары отсюда. Без `owner_id` и `machine_id`
/// возвращаются все машины.
pub async fn offerings(
    conn: &mut PgConnection,
    owner_id: Option<Uuid>,
    machine_id: Option<Uuid>,
) -> Result<std::collections::BTreeSet<Offering>, sqlx::Error> {
    let rows: Vec<(Uuid, String, String, String, serde_json::Value)> = sqlx::query_as(
        "select h.machine_id,h.harness,h.provider,h.account,h.models from machine_harnesses h
           join machines m on m.id=h.machine_id
          where ($1::uuid is null or m.owner_id=$1) and ($2::uuid is null or h.machine_id=$2)",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = std::collections::BTreeSet::new();
    for (machine_id, harness, provider, account, models) in rows {
        let subscriptions = models
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| subscription_of(&harness, model["id"].as_str()?))
            // Подписку со своим харнессом уже предлагает строка харнесса.
            .filter(|subscription| !known_provider(subscription.id))
            .map(|subscription| subscription.id.to_owned());
        for provider in subscriptions.chain([provider]) {
            out.insert(Offering {
                provider,
                account: account.clone(),
                machine_id,
            });
        }
    }
    // Именованные пары видны по объявленному источнику на машине владельца, в том
    // числе Pi-only без строки OpenCode. Это только видимость и события лимитов:
    // объявление не назначает опросчик и не запускает прямой опрос само по себе.
    let named: Vec<(Uuid, String)> = sqlx::query_as(
        "select s.machine_id, s.account
           from go_profile_sources s
           join machines m on m.id=s.machine_id
           join quota_pair_lifecycle l
             on l.owner_id=m.owner_id and l.provider='opencode'
            and l.account=s.account and l.mode='named'
          where ($1::uuid is null or m.owner_id=$1)
            and ($2::uuid is null or s.machine_id=$2)
          order by s.machine_id, s.account collate \"C\"",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    for (machine_id, account) in named {
        out.insert(Offering {
            provider: "opencode".into(),
            account,
            machine_id,
        });
    }
    Ok(out)
}

/// Машины всех владельцев, предлагающие пару, по порядку.
pub(crate) async fn offering_machines(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut machines: Vec<Uuid> = offerings(conn, None, None)
        .await?
        .into_iter()
        .filter(|o| o.provider == provider && o.account == account)
        .map(|o| o.machine_id)
        .collect();
    machines.sort_unstable();
    Ok(machines)
}

/// Пары (провайдер, учётная запись), которые сейчас предлагает хотя бы одна машина владельца.
pub async fn offered_accounts(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let mut pairs: Vec<(String, String)> = offerings(conn, Some(owner_id), None)
        .await?
        .into_iter()
        .map(|o| (o.provider, o.account))
        .collect();
    pairs.dedup();
    Ok(pairs)
}
/// Текущие лимиты для владельца: только провайдеры из каталога его машин.
/// Строки остальных провайдеров и их история остаются в базе и возвращаются вместе с харнессом.
pub async fn shown(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<Vec<ProviderLimits>, sqlx::Error> {
    shown_filtered(conn, owner_id, None, None).await
}

/// То же с необязательным фильтром пары: его использует клиент после адресной
/// инвалидации, чтобы перечитать одну пару без обхода всех окон и пар.
pub async fn shown_filtered(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider_filter: Option<&str>,
    account_filter: Option<&str>,
) -> Result<Vec<ProviderLimits>, sqlx::Error> {
    shown_with_readings(
        conn,
        owner_id,
        provider_filter,
        account_filter,
        Utc::now(),
        &LimitsConfig::default(),
    )
    .await
}

pub(crate) async fn shown_with_readings(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider_filter: Option<&str>,
    account_filter: Option<&str>,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<Vec<ProviderLimits>, sqlx::Error> {
    let offered = offered_accounts(&mut *conn, owner_id).await?;
    let matches = |provider: &str, account: &str| {
        provider_filter.is_none_or(|wanted| wanted == provider)
            && account_filter.is_none_or(|wanted| wanted == account)
    };
    let offered_matching: Vec<(String, String)> = offered
        .iter()
        .filter(|(provider, account)| matches(provider, account))
        .cloned()
        .collect();
    if offered_matching.is_empty() {
        return Ok(Vec::new());
    }
    let only = match (provider_filter, account_filter) {
        (Some(provider), Some(account))
            if offered_matching
                .iter()
                .any(|(p, a)| p == provider && a == account) =>
        {
            Some((provider, account))
        }
        _ => None,
    };
    // Прямые пары OpenCode Go определяются текущим режимом жизненного цикла пары,
    // а не историческими state/snapshot после возврата в прежний канал.
    let named_candidates: Vec<String> = offered_matching
        .iter()
        .filter(|(provider, _)| provider == "opencode")
        .map(|(_, account)| account.clone())
        .collect();
    let named_pairs = if named_candidates.is_empty() {
        Vec::new()
    } else {
        crate::go_sources::subscription_readings::read_rows(
            &mut *conn,
            owner_id,
            Some(&named_candidates),
            now,
        )
        .await?
    };
    let named_accounts: Vec<_> = named_pairs
        .iter()
        .map(|reading| reading.account.as_str())
        .collect();
    let mut rows: Vec<ProviderLimits> = current_rows(&mut *conn, only, &named_accounts, now)
        .await?
        .into_iter()
        .filter(|p| {
            offered_matching
                .iter()
                .any(|(provider, account)| *provider == p.provider && *account == p.account)
        })
        .collect();
    // У Pi нет понятия лимитов: его пустая строка только сбивает полосу и отчёт,
    // а с первым окном строка вернётся сама.
    rows.retain(|row| row.provider != "pi" || row.has_windows());

    let opencode_status = match rows
        .iter()
        .find(|row| row.provider == "opencode")
        .and_then(|row| row.status.clone())
    {
        Some(status) => Some(status),
        None if !named_pairs.is_empty() => crate::provider_status::load_all(&mut *conn, now)
            .await?
            .get("opencode")
            .cloned(),
        None => None,
    };
    for reading in &named_pairs {
        let account = &reading.account;
        if rows
            .iter()
            .any(|row| row.provider == "opencode" && row.account == *account)
        {
            continue;
        }
        rows.push(ProviderLimits {
            provider: "opencode".into(),
            account: account.clone(),
            plan: plan(&mut *conn, "opencode", account).await?,
            weekly: None,
            five_hour: None,
            monthly: None,
            weekly_fable: None,
            weekly_reserve_active: false,
            weekly_reserve_resets_at: None,
            five_hour_absent: false,
            five_hour_absent_at: None,
            data_confidence: DataConfidence::Exact,
            credential_expires_at: None,
            credits: None,
            machine_credentials: Vec::new(),
            machine_credits: Vec::new(),
            status: opencode_status.clone(),
            direct: None,
            subscription: None,
        });
    }
    rows.sort_by(|left, right| {
        (left.provider.as_str(), left.account.as_str())
            .cmp(&(right.provider.as_str(), right.account.as_str()))
    });
    for reading in &named_pairs {
        let Some(row) = rows
            .iter_mut()
            .find(|row| row.provider == "opencode" && row.account == reading.account)
        else {
            continue;
        };
        let poller = reading.poller();
        let consumers = reading.consumers(&mut *conn, owner_id).await?;
        let subscription = reading.project(now, limits, &consumers);

        let windows = reading.windows();
        let forecasts = reading
            .forecasts(&mut *conn, owner_id, &windows, now, limits)
            .await?;
        let mut states = windows
            .into_iter()
            .zip(forecasts)
            .map(|(window, forecast)| {
                let window = window?;
                Some(WindowState {
                    used_permille: u16::from(window.percent) * 10,
                    resets_at: Some(window.resets_at),
                    observed_at: reading.observed_at?,
                    forecast,
                    status: Some(window.status),
                })
            });
        row.five_hour = states.next().flatten();
        row.weekly = states.next().flatten();
        row.monthly = states.next().flatten();
        row.weekly_fable = None;
        row.five_hour_absent = false;
        row.five_hour_absent_at = None;
        row.subscription = Some(subscription);
        row.direct = Some(DirectPoll {
            consumers: if poller.is_some() {
                consumers
                    .into_iter()
                    .filter(|consumer| consumer.ready)
                    .map(|consumer| DirectConsumer {
                        machine_id: consumer.machine_id,
                        machine_name: consumer.machine_name,
                        harness: consumer.harness,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            poller,
            started_at: reading.observed_at,
            fetched_at: reading.fetched_at,
            received_at: reading.received_at,
            failure: reading.failure(),
            in_flight: reading.in_flight,
        });
    }
    for row in &mut rows {
        row.credential_expires_at =
            credential_expires_at(&mut *conn, owner_id, &row.provider, &row.account).await?;
        row.credits = credits(&mut *conn, owner_id, &row.provider, &row.account).await?;
        row.machine_credentials =
            machine_credentials(&mut *conn, owner_id, &row.provider, &row.account).await?;
        row.machine_credits =
            machine_credits(&mut *conn, owner_id, &row.provider, &row.account).await?;
    }
    Ok(rows)
}

/// Самый ранний конец входа провайдера среди машин владельца с этой учётной записью:
/// вход свой на каждой машине, и дата другой учётной записи в строку не попадает.
pub async fn credential_expires_at(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "select min(pc.expires_at) from provider_credentials pc
         join machines m on m.id=pc.machine_id
         where m.owner_id=$1 and pc.provider=$2 and ",
        account_of_machine!()
    ))
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_one(conn)
    .await
}

/// Конец входа по машинам учётной записи: каждая машина называется своим именем.
pub async fn machine_credentials(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<Vec<MachineCredential>, sqlx::Error> {
    let rows: Vec<(Uuid, String, Option<DateTime<Utc>>)> = sqlx::query_as(concat!(
        "select m.id,m.name,pc.expires_at from provider_credentials pc
         join machines m on m.id=pc.machine_id
         where m.owner_id=$1 and pc.provider=$2 and ",
        account_of_machine!(),
        " order by m.name, m.id"
    ))
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(machine_id, machine_name, expires_at)| MachineCredential {
            machine_id,
            machine_name,
            expires_at,
        })
        .collect())
}

/// Дата конца входа из кадра `result` Claude Code. Дата заменяется только более поздним
/// наблюдением: пересланная старая запись после повторного входа её не откатывает.
pub async fn record_credential_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
    expires_at: DateTime<Utc>,
    observed_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    if !known_provider(provider) {
        return Err(sqlx::Error::InvalidArgument(
            "unknown limit provider".into(),
        ));
    }
    let observed_at = DateTime::from_timestamp_micros(observed_at.timestamp_micros())
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid credential time".into()))?;
    let observed_at = clamp_to_now(observed_at, now);
    let stored: Option<DateTime<Utc>> = sqlx::query_scalar(
        "insert into provider_credentials(machine_id,provider,expires_at,observed_at)
         values($1,$2,$3,$4)
         on conflict(machine_id,provider) do update
           set expires_at=excluded.expires_at,observed_at=excluded.observed_at
           where provider_credentials.observed_at < excluded.observed_at
         returning expires_at",
    )
    .bind(machine_id)
    .bind(provider)
    .bind(expires_at)
    .bind(observed_at)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(stored.is_some())
}

/// Сбросы лимитов провайдера с самой свежей машины владельца.
#[derive(Clone, Debug, Serialize)]
pub struct Credits {
    /// Сколько сбросов доступно; `None` — провайдер их ещё не называл.
    pub reset_count: Option<u32>,
    pub resets: Vec<Reset>,
    pub observed_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Reset {
    /// Заголовок от провайдера; пусто — «Сброс лимитов».
    pub title: String,
    /// `None` — сброс не сгорает.
    pub expires_at: Option<DateTime<Utc>>,
    pub granted_at: Option<DateTime<Utc>>,
}

/// Самые свежие сбросы провайдера среди машин владельца с этой учётной записью.
pub async fn credits(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<Option<Credits>, sqlx::Error> {
    let row = sqlx::query(concat!(
        "select pc.reset_count,pc.resets,pc.observed_at from provider_credits pc
         join machines m on m.id=pc.machine_id
         where m.owner_id=$1 and pc.provider=$2 and ",
        account_of_machine!(),
        " order by pc.observed_at desc limit 1"
    ))
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(credits_from_row).transpose()
}

/// Сбросы лимитов по машинам учётной записи: каждая машина называется своим именем.
pub async fn machine_credits(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<Vec<MachineCredits>, sqlx::Error> {
    let rows = sqlx::query(concat!(
        "select m.id as machine_id,m.name as machine_name,pc.reset_count,pc.resets,pc.observed_at
         from provider_credits pc
         join machines m on m.id=pc.machine_id
         where m.owner_id=$1 and pc.provider=$2 and ",
        account_of_machine!(),
        " order by m.name, m.id"
    ))
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(MachineCredits {
                machine_id: row.try_get("machine_id")?,
                machine_name: row.try_get("machine_name")?,
                credits: credits_from_row(row)?,
            })
        })
        .collect()
}

fn credits_from_row(row: &sqlx::postgres::PgRow) -> Result<Credits, sqlx::Error> {
    let resets: Vec<Reset> = row
        .try_get::<serde_json::Value, _>("resets")?
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|reset| Reset {
                    title: reset["title"].as_str().unwrap_or_default().to_owned(),
                    expires_at: reset["expires_at_ms"]
                        .as_u64()
                        .and_then(|ms| timestamp(ms).ok().flatten()),
                    granted_at: reset["granted_at_ms"]
                        .as_u64()
                        .and_then(|ms| timestamp(ms).ok().flatten()),
                })
                .collect()
        })
        .unwrap_or_default();
    let count: Option<i32> = row.try_get("reset_count")?;
    Ok(Credits {
        reset_count: count.and_then(|count| u32::try_from(count).ok()),
        resets,
        observed_at: row.try_get("observed_at")?,
    })
}

/// Сбросы из отчёта машины. Что машина не знает, не затирается: прежняя строка хранит
/// свои сбросы, пока не придёт знающее наблюдение.
pub async fn record_credits_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
    credits: &canterlot_proto::worker::v1::ProviderCredits,
    observed_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    if !known_provider(provider) {
        return Err(sqlx::Error::InvalidArgument(
            "unknown limit provider".into(),
        ));
    }
    if !credits.resets_known {
        return Ok(false);
    }
    let observed_at = DateTime::from_timestamp_micros(observed_at.timestamp_micros())
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid credits time".into()))?;
    let observed_at = clamp_to_now(observed_at, now);
    // Список может быть короче счёта: хаб показывает счёт и то, что провайдер назвал.
    let resets: serde_json::Value = credits
        .resets
        .iter()
        .take(64)
        .map(|reset| {
            json!({
                "title": reset.title.chars().take(200).collect::<String>(),
                "expires_at_ms": reset.expires_at_ms,
                "granted_at_ms": reset.granted_at_ms,
            })
        })
        .collect();
    let stored: Option<DateTime<Utc>> = sqlx::query_scalar(
        "insert into provider_credits(machine_id,provider,reset_count,resets,observed_at)
         values($1,$2,$3,$4,$5)
         on conflict(machine_id,provider) do update
           set reset_count=excluded.reset_count,resets=excluded.resets,observed_at=excluded.observed_at
           where provider_credits.observed_at < excluded.observed_at
         returning observed_at",
    )
    .bind(machine_id)
    .bind(provider)
    .bind(i64::from(credits.reset_count))
    .bind(resets)
    .bind(observed_at)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(stored.is_some())
}
/// Каталог машин владельца изменил набор провайдеров: клиенты убирают ушедших,
/// а вернувшиеся получают свои окна событиями `limits_changed`.
pub(crate) async fn emit_offered_changed(
    conn: &mut PgConnection,
    owner_id: Uuid,
    before: &[(String, String)],
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let after = offered_accounts(&mut *conn, owner_id).await?;
    if after == before {
        return Ok(());
    }
    // `providers` читают клиенты без учётных записей, `accounts` — клиенты с ними.
    let providers: Vec<&str> = {
        let mut names: Vec<&str> = after
            .iter()
            .map(|(provider, _)| provider.as_str())
            .collect();
        names.dedup();
        names
    };
    let accounts: Vec<serde_json::Value> = after
        .iter()
        .map(|(provider, account)| json!({"provider": provider, "account": account}))
        .collect();
    events::append(
        &mut *conn,
        NewEvent {
            scope: Scope::Conversations { owner_id },
            kind: "limits_providers_changed",
            conversation_id: None,
            execution_id: None,
            payload: json!({ "providers": providers, "accounts": accounts }),
            correlation_id,
        },
    )
    .await?;
    for (provider, account) in after.iter().filter(|pair| !before.contains(pair)) {
        for window in [
            Window::FiveHour,
            Window::Weekly,
            Window::Monthly,
            Window::WeeklyFable,
        ] {
            emit_changed(
                &mut *conn,
                owner_id,
                provider,
                account,
                window,
                correlation_id,
            )
            .await?;
        }
        if provider == "opencode" {
            emit_pair_invalidated(&mut *conn, owner_id, account, correlation_id).await?;
        }
    }
    Ok(())
}
pub(crate) async fn stored_provider(
    pool: &PgPool,
    provider: &str,
    account: &str,
) -> Result<Option<ProviderLimits>, sqlx::Error> {
    Ok(
        current_for(&mut *pool.acquire().await?, Some((provider, account)))
            .await?
            .into_iter()
            .next(),
    )
}
fn legacy_testkit_db_fallback(_channel: &LegacyControlChannel) -> bool {
    #[cfg(feature = "testkit")]
    {
        _channel.testkit_legacy_db_fallback && _channel.report_scopes.is_none()
    }
    #[cfg(not(feature = "testkit"))]
    {
        false
    }
}

fn legacy_channel_available(channel: &LegacyControlChannel) -> bool {
    match channel.availability {
        Availability::Available => true,
        Availability::Degraded => !channel.data_was_attached,
        Availability::Unavailable => false,
    }
}

/// Проверка соединения и действующего режима без обращения к базе: согласованный
/// `pilot_v1`, живой поток данных, подтверждённая текущим отчётом область,
/// отсутствие спора и подавления, объявленный адрес OpenCode при согласованной
/// возможности. Прежний каталог в базе не заменяет текущий отчёт.
fn legacy_channel_structure_allowed_inner(
    channel: &LegacyControlChannel,
    provider: &str,
    account: &str,
    allow_pending: bool,
) -> bool {
    if !canterlot_proto::limits::valid_account(account)
        || !legacy_channel_available(channel)
        || (!allow_pending && channel.report_sync_pending)
        || !channel
            .capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_PILOT_V1)
    {
        return false;
    }
    let scope_allowed = match channel.report_scopes.as_ref() {
        Some(scopes) => scopes.iter().any(|(known_provider, known_account)| {
            known_provider == provider && known_account == account
        }),
        None => legacy_testkit_db_fallback(channel),
    };
    if !scope_allowed {
        return false;
    }
    if provider == "opencode" {
        if channel.disputed || channel.suppressed {
            return false;
        }
        if channel
            .capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
            && channel.announced_account.as_deref() != Some(account)
            && !(channel.announced_account.is_none() && legacy_testkit_db_fallback(channel))
        {
            return false;
        }
    }
    true
}

pub(crate) fn legacy_channel_structure_allowed(
    channel: &LegacyControlChannel,
    provider: &str,
    account: &str,
) -> bool {
    legacy_channel_structure_allowed_inner(channel, provider, account, false)
}

/// Согласованный OpenCode ещё не получил разрешающий статус: старые снимки и
/// опросы нельзя выдавать раньше него.
pub(crate) fn legacy_go_awaiting_status(channel: &LegacyControlChannel, provider: &str) -> bool {
    provider == "opencode"
        && channel
            .capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
        && !channel.status_allowed
}

pub(crate) fn legacy_go_snapshot_ready(channel: &LegacyControlChannel, account: &str) -> bool {
    !channel.report_sync_pending
        && !channel.snapshot_synced
        && !channel.snapshot_queued
        && legacy_channel_structure_allowed(channel, "opencode", account)
        && !legacy_go_awaiting_status(channel, "opencode")
        && channel.report_scopes.as_ref().is_some_and(|scopes| {
            scopes
                .iter()
                .any(|(provider, known)| provider == "opencode" && known == account)
        })
}

/// Единое правило адресата старых снимков и запросов лимитов: текущее соединение,
/// подтверждённая область отчёта, активный прежний режим пары и для OpenCode
/// объявленный на этом же соединении адрес, а не общий список видимых пар.
pub(crate) async fn legacy_limits_address_allowed_inner(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
    account: &str,
    channel: &LegacyControlChannel,
    allow_pending: bool,
) -> Result<bool, sqlx::Error> {
    if !legacy_channel_structure_allowed_inner(channel, provider, account, allow_pending) {
        return Ok(false);
    }
    let legacy_db_scope = legacy_testkit_db_fallback(channel);
    if provider == "opencode" {
        let suppressed_or_named: bool = sqlx::query_scalar(
            "select exists(
               select 1 from machines m
                 join quota_pair_lifecycle l on l.owner_id=m.owner_id
                where m.id=$1 and l.provider='opencode' and l.account=$2 and l.mode='named')
           or exists(select from go_legacy_shutdown_scope where machine_id=$1)",
        )
        .bind(machine_id)
        .bind(account)
        .fetch_one(&mut *conn)
        .await?;
        if suppressed_or_named {
            return Ok(false);
        }
        if legacy_db_scope {
            return opencode_legacy_scope(conn, machine_id, account).await;
        }
        return Ok(true);
    }
    if legacy_db_scope {
        return Ok(offerings(conn, None, Some(machine_id))
            .await?
            .into_iter()
            .any(|offering| offering.provider == provider && offering.account == account));
    }
    Ok(true)
}

pub(crate) async fn legacy_limits_address_allowed(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
    account: &str,
    channel: &LegacyControlChannel,
) -> Result<bool, sqlx::Error> {
    legacy_limits_address_allowed_inner(conn, machine_id, provider, account, channel, false).await
}

pub(crate) async fn legacy_poll_channel(
    pool: &PgPool,
    registry: &Registry,
    provider: &str,
    account: &str,
    machines: Vec<Uuid>,
) -> Result<Option<LegacyControlChannel>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    for machine in machines {
        let Some(channel) = registry.legacy_control_channel(machine) else {
            continue;
        };
        if channel.availability != Availability::Available {
            continue;
        }
        if legacy_limits_address_allowed(&mut conn, machine, provider, account, &channel).await? {
            return Ok(Some(channel));
        }
    }
    Ok(None)
}

/// Последняя проверка перед выдачей уже стоящего в очереди старого пакета лимитов:
/// смена режима, соединения или адреса между отбором и отправкой его отменяет.
/// Идёт в транзакции резервирования опроса, не занимая второе соединение пула.
pub(crate) async fn legacy_queued_channel_allowed_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    reserved: &LegacyControlChannel,
    provider: &str,
    account: &str,
    controlled: &mut Option<crate::go_usage::legacy_drain::ControlledPoll>,
) -> Result<bool, sqlx::Error> {
    let machine_id = reserved.machine_id;
    let connection_id = reserved.connection_id;
    let incarnation = reserved.incarnation;
    let Some(channel) = registry.legacy_control_channel_for_connection(machine_id, connection_id)
    else {
        return Ok(false);
    };
    if channel.incarnation != incarnation
        || channel.availability != Availability::Available
        || !legacy_channel_structure_allowed(&channel, provider, account)
    {
        return Ok(false);
    }
    let legacy_db_scope = legacy_testkit_db_fallback(&channel);
    if provider != "opencode" {
        if !legacy_db_scope {
            return Ok(true);
        }
        sqlx::query("set local lock_timeout = '20ms'")
            .execute(&mut *conn)
            .await?;
        let allowed = match offerings(&mut *conn, None, Some(machine_id)).await {
            Ok(offerings) => offerings
                .into_iter()
                .any(|offering| offering.provider == provider && offering.account == account),
            Err(error)
                if error
                    .as_database_error()
                    .and_then(|error| error.code())
                    .as_deref()
                    == Some("55P03") =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        return Ok(allowed);
    }
    sqlx::query("set local lock_timeout = '20ms'")
        .execute(&mut *conn)
        .await?;
    let Some(owner_id) =
        sqlx::query_scalar("select owner_id from machines where id=$1 for no key update")
            .bind(machine_id)
            .fetch_optional(&mut *conn)
            .await?
    else {
        return Ok(false);
    };
    let lock = async {
        crate::go_usage::legacy_drain::lock_owner_in_tx(conn, owner_id).await?;
        crate::go_usage::lock_poll_pair_in_tx(conn, owner_id, account).await
    };
    if let Err(error) = lock.await {
        if error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref()
            == Some("55P03")
        {
            return Ok(false);
        }
        return Err(error);
    }
    let suppressed_or_named: bool = match sqlx::query_scalar(
        "select exists(
           select 1 from machines m
             join quota_pair_lifecycle l on l.owner_id=m.owner_id
            where m.id=$1 and l.provider='opencode' and l.account=$2 and l.mode='named')
           or exists(select from go_legacy_shutdown_scope where machine_id=$1)",
    )
    .bind(machine_id)
    .bind(account)
    .fetch_one(&mut *conn)
    .await
    {
        Ok(value) => value,
        Err(error)
            if error
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref()
                == Some("55P03") =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if suppressed_or_named {
        return Ok(false);
    }
    if legacy_db_scope && !opencode_legacy_scope(&mut *conn, machine_id, account).await? {
        return Ok(false);
    }
    let Some(fresh) = registry.legacy_control_channel_for_connection(machine_id, connection_id)
    else {
        return Ok(false);
    };
    if fresh.incarnation != incarnation
        || !legacy_channel_structure_allowed(&fresh, provider, account)
    {
        return Ok(false);
    }
    let untracked = !fresh
        .capabilities
        .iter()
        .any(|cap| cap == canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1);
    *controlled = crate::go_usage::legacy_drain::reserve_poll_in_tx(
        conn,
        registry,
        owner_id,
        machine_id,
        incarnation,
        account,
        untracked,
    )
    .await?;
    Ok(true)
}

/// Снимает резерв опроса, если кадр так и не был передан потоку: отменённый
/// старым каталогом опрос не должен подавлять свежий запрос интервалом.
pub(crate) async fn release_poll_claim(
    pool: &PgPool,
    provider: &str,
    account: &str,
    claimed_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let bounded = async {
        let mut tx = crate::db::begin(pool).await?;
        sqlx::query("set local lock_timeout = '20ms'")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "delete from limit_polls where provider=$1 and account=$2 and last_requested_at=$3",
        )
        .bind(provider)
        .bind(account)
        .bind(claimed_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    };
    match tokio::time::timeout(std::time::Duration::from_millis(150), bounded).await {
        Ok(result) => result,
        Err(_) => Ok(()),
    }
}

pub(crate) enum LegacyQueuedState {
    Deliver,
    Pending,
    Drop,
}

pub(crate) async fn legacy_queued_delivery_state(
    pool: &PgPool,
    registry: &Registry,
    machine_id: Uuid,
    connection_id: Uuid,
    command: &ControlDown,
) -> LegacyQueuedState {
    let Some(frame) = crate::limits_boundary::quota_frame_info(command) else {
        return LegacyQueuedState::Deliver;
    };
    let (provider, account, snapshot_ok) = (
        frame.provider.as_str(),
        frame.account.as_str(),
        frame.snapshot_ok,
    );
    let Some(channel) = registry.legacy_control_channel_for_connection(machine_id, connection_id)
    else {
        return LegacyQueuedState::Drop;
    };
    if channel.report_apply_pending || channel.report_sync_pending {
        return LegacyQueuedState::Pending;
    }
    if !snapshot_ok || !legacy_channel_structure_allowed(&channel, provider, account) {
        return LegacyQueuedState::Drop;
    }
    if (frame.is_snapshot || frame.is_poll) && legacy_go_awaiting_status(&channel, provider) {
        return LegacyQueuedState::Pending;
    }
    if frame.is_poll && channel.availability != Availability::Available {
        return LegacyQueuedState::Drop;
    }
    if provider != "opencode" {
        return LegacyQueuedState::Deliver;
    }
    let bounded = async {
        let mut tx = crate::db::begin(pool).await?;
        sqlx::query("set local lock_timeout = '20ms'")
            .execute(&mut *tx)
            .await?;
        let suppressed_or_named: bool = sqlx::query_scalar(
            "select exists(
               select 1 from machines m
                 join quota_pair_lifecycle l on l.owner_id=m.owner_id
                where m.id=$1 and l.provider='opencode' and l.account=$2 and l.mode='named')
           or exists(select from go_legacy_shutdown_scope where machine_id=$1)",
        )
        .bind(machine_id)
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
        Ok::<bool, sqlx::Error>(!suppressed_or_named)
    };
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_millis(150), bounded).await,
        Ok(Ok(true))
    ) {
        return LegacyQueuedState::Drop;
    }
    let Some(fresh) = registry.legacy_control_channel_for_connection(machine_id, connection_id)
    else {
        return LegacyQueuedState::Drop;
    };
    if fresh.report_apply_pending || fresh.report_sync_pending {
        return LegacyQueuedState::Pending;
    }
    if legacy_channel_structure_allowed(&fresh, provider, account)
        && (provider != "opencode"
            || !frame.is_poll
            || fresh.availability == Availability::Available)
    {
        LegacyQueuedState::Deliver
    } else {
        LegacyQueuedState::Drop
    }
}

/// Начальная синхронизация OpenCode после подтверждения объявления или
/// восстановления после таймаута: шлёт текущий снимок пары на то же соединение,
/// если старый путь разрешён и снимок ещё не был поставлен.
pub(crate) async fn push_confirmed_opencode_snapshot(
    pool: &PgPool,
    registry: &Registry,
    machine_id: Uuid,
    connection_id: Uuid,
    account: &str,
) -> Result<(), sqlx::Error> {
    crate::limits_boundary::push_confirmed_opencode_snapshot(
        pool,
        registry,
        machine_id,
        connection_id,
        account,
    )
    .await
}

/// Снимок состояния пары уходит только подтверждённым прежним адресатам через
/// единую границу старых сообщений лимитов.
pub async fn push_limits_snapshot(
    pool: &PgPool,
    registry: &Registry,
    provider: &str,
    account: &str,
) -> Result<usize, sqlx::Error> {
    crate::limits_boundary::push_limits_snapshot(pool, registry, provider, account).await
}

pub(crate) async fn push_machine_snapshot(
    pool: &PgPool,
    registry: &Registry,
    machine: Uuid,
    link: crate::session::ReportLink,
) -> Result<(), sqlx::Error> {
    crate::limits_boundary::push_machine_snapshot(pool, registry, machine, link).await
}

pub(crate) async fn push_retry_snapshots(
    pool: &PgPool,
    registry: &Registry,
    machine: Uuid,
    link: crate::session::ReportLink,
) -> Result<(), sqlx::Error> {
    crate::limits_boundary::push_retry_snapshots(pool, registry, machine, link).await
}

#[derive(Debug, sqlx::FromRow, Serialize, utoipa::ToSchema)]
pub struct UsageDay {
    pub day: NaiveDate,
    pub provider: String,
    /// Учётная запись провайдера, на которой шли ходы.
    pub account: String,
    pub conversation_id: Uuid,
    pub model: String,
    pub agent: String,
    pub runs: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub weekly_delta_permille: i64,
    pub overlapped_runs: i64,
}
pub async fn usage_by_day(
    pool: &PgPool,
    owner_id: Uuid,
    provider: Option<&str>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    tz: &str,
) -> Result<Vec<UsageDay>, sqlx::Error> {
    let valid: bool =
        sqlx::query_scalar("select exists(select 1 from pg_timezone_names where name=$1)")
            .bind(tz)
            .fetch_one(pool)
            .await?;
    if !valid {
        return Err(sqlx::Error::InvalidArgument("invalid timezone".into()));
    }
    // Прирост недели хода засчитывается один раз, в строке с наибольшим расходом токенов.
    sqlx::query_as("with ranked as (select r.started_at,r.provider,r.account,coalesce(c.side_of,r.conversation_id) conversation_id,r.overlapped,r.exact,r.weekly_before_permille,r.weekly_after_permille,u.model,u.agent,u.input_tokens,u.output_tokens,u.cache_read_tokens,u.cache_write_tokens,row_number() over (partition by r.input_command_id order by u.input_tokens+u.output_tokens+u.cache_write_tokens desc,u.model,u.agent) rn from runs r join conversations c on c.id=r.conversation_id join run_model_usage u using(input_command_id) where c.owner_id=$1 and c.trashed_at is null and ($2::text is null or r.provider=$2) and r.started_at >= $3 and r.started_at < $4 and r.provider is not null) select date_trunc('day',started_at at time zone $5)::date as day,provider,account,conversation_id,model,agent,count(*)::bigint as runs,sum(input_tokens)::bigint as input_tokens,sum(output_tokens)::bigint as output_tokens,sum(cache_read_tokens)::bigint as cache_read_tokens,sum(cache_write_tokens)::bigint as cache_write_tokens,coalesce(sum(case when rn=1 and not overlapped and exact and weekly_after_permille>=weekly_before_permille then weekly_after_permille-weekly_before_permille else 0 end),0)::bigint as weekly_delta_permille,count(*) filter(where overlapped or not exact)::bigint as overlapped_runs from ranked group by day,provider,account,conversation_id,model,agent order by day,provider,account,conversation_id,model,agent")
 .bind(owner_id).bind(provider).bind(from).bind(to).bind(tz).fetch_all(pool).await
}
pub async fn series(
    pool: &PgPool,
    provider: &str,
    account: &str,
    window: Window,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<(DateTime<Utc>, u16)>, sqlx::Error> {
    let rows:Vec<(DateTime<Utc>,i32)>=sqlx::query_as("select observed_at,used_permille from limit_snapshots where provider=$1 and account=$5 and window_kind=$2 and observed_at >= $3 and observed_at < $4 order by observed_at,id").bind(provider).bind(window.as_str()).bind(from).bind(to).bind(account).fetch_all(pool).await?;
    rows.into_iter()
        .map(|(at, used)| {
            Ok((
                at,
                u16::try_from(used)
                    .map_err(|_| sqlx::Error::Protocol("invalid stored limit".into()))?,
            ))
        })
        .collect()
}
