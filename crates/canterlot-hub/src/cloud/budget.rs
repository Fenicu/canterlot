//! Деньги облака: настройки владельца, остаток бюджета, пороговые оповещения и помощь
//! автоматическому режиму. Все суммы — целые копейки, месяц — календарный по Москве.
//!
//! Настройки живут в единственной строке `cloud_budget` и меняются только владельцем.
//! Ревизия защищает карточку от устаревшего значения, если владелец правил бюджет, пока
//! карточка была открыта.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

use super::windows::{self, Pricing};
use crate::config::CloudConfig;
use crate::machines::RunnerAvailability;

/// Непрерывная недоступность/пауза раннера, после которой автоматический режим может стартовать.
pub const UNAVAILABLE_FOR: TimeDelta = TimeDelta::minutes(10);
/// Порог ожидающей работы автоматического режима и карточки хаба.
pub const MIN_WAITING_MINUTES: i64 = 60;
/// Жёсткий предел автоматического окна.
pub const AUTO_MAX_CAP_MINUTES: u32 = 240;
/// Наименьший предел окна, открытого ради задач под гейт. Холодная облачная машина сначала
/// собирает образ гейта (около 10 минут через прокси выхода) и слабее раннера владельца, так
/// что гейт идёт вдвое-втрое дольше своей оценки: для оценки 15 минут это 10 + 45 минут, плюс
/// запас на простой до удаления. Оценка с запасом (`ожидание + 30`) для задачи на 10–15 минут
/// дала бы 40–45 минут, и окно кончалось бы раньше гейта.
pub const GATE_MIN_CAP_MINUTES: u32 = 90;

/// Профиль в настройках бюджета: размеры машины и две ставки часа у провайдера на момент
/// чтения. Цена часа работающей машины — их сумма.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProfileView {
    pub cores: u32,
    pub memory_gb: u32,
    pub disk_gb: u32,
    /// Машина с публичным адресом: платится, пока машина есть в каталоге.
    pub compute_kopecks_per_hour: i64,
    /// Диск: платится, пока есть диск.
    pub disk_kopecks_per_hour: i64,
}

impl From<&windows::PricedProfile> for ProfileView {
    fn from(profile: &windows::PricedProfile) -> Self {
        Self {
            cores: profile.cores,
            memory_gb: profile.memory_gb,
            disk_gb: profile.disk_gb,
            compute_kopecks_per_hour: profile.compute_kopecks_per_hour,
            disk_kopecks_per_hour: profile.disk_kopecks_per_hour,
        }
    }
}

/// Всё, что показывает экран бюджета владельца и инструмент `runners_list`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BudgetView {
    /// Месяц, за который посчитан расход (`YYYY-MM`, Европа/Москва).
    pub month: String,
    pub monthly_budget_kopecks: i64,
    /// Законченные окна по итоговой цене плюс живые по резерву, а если живое окно уже стоит
    /// дороже резерва, по набежавшей цене.
    pub spent_kopecks: i64,
    pub remaining_kopecks: i64,
    pub auto_mode: bool,
    pub revision: i64,
    pub provider_block_code: Option<String>,
    pub provider_block_at: Option<DateTime<Utc>>,
    /// Облако настроено на хабе: без этого настройки бюджета показывать нечего.
    pub configured: bool,
    /// Профили из конфигурации с текущими ставками часа (только чтение).
    pub profiles: Vec<ProfileView>,
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// Владелец изменил настройку, пока карточка была открыта.
    #[error("stale_revision")]
    Stale,
    #[error("invalid_request")]
    Invalid(&'static str),
    #[error("db_error")]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub monthly_budget_kopecks: i64,
    pub auto_mode: bool,
    pub base_revision: i64,
}

/// Изменение настроек владельцем под ревизией: устаревшая ревизия ничего не меняет.
pub async fn update_in_tx(conn: &mut PgConnection, update: &Update) -> Result<i64, UpdateError> {
    if update.monthly_budget_kopecks < 0 {
        return Err(UpdateError::Invalid("monthly_budget_kopecks"));
    }
    if update.base_revision < 0 {
        return Err(UpdateError::Invalid("base_revision"));
    }
    let revision: Option<i64> = sqlx::query_scalar(
        "update cloud_budget
            set monthly_budget_kopecks = $1, auto_mode = $2, revision = revision + 1
          where singleton and revision = $3
         returning revision",
    )
    .bind(update.monthly_budget_kopecks)
    .bind(update.auto_mode)
    .bind(update.base_revision)
    .fetch_optional(&mut *conn)
    .await?;
    revision.ok_or(UpdateError::Stale)
}

/// Чтение настроек и расхода для ответа владельцу. Цены профилей передаёт вызывающая
/// сторона: сетевой вызов провайдера не должен идти из транзакции.
pub async fn view(
    conn: &mut PgConnection,
    pricing: Option<&Pricing>,
    configured: bool,
) -> Result<BudgetView, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        monthly_budget_kopecks: i64,
        auto_mode: bool,
        revision: i64,
        provider_block_code: Option<String>,
        provider_block_at: Option<DateTime<Utc>>,
    }
    let row: Row = sqlx::query_as(
        "select monthly_budget_kopecks, auto_mode, revision, provider_block_code, provider_block_at
           from cloud_budget where singleton",
    )
    .fetch_one(&mut *conn)
    .await?;
    let now = Utc::now();
    let month = windows::month_of(now);
    let spent = windows::spent_in_month(conn, &month, now).await?;
    let profiles = pricing.map_or_else(Vec::new, |pricing| {
        pricing.profiles.iter().map(ProfileView::from).collect()
    });
    Ok(BudgetView {
        month,
        monthly_budget_kopecks: row.monthly_budget_kopecks,
        spent_kopecks: spent,
        remaining_kopecks: row.monthly_budget_kopecks.saturating_sub(spent),
        auto_mode: row.auto_mode,
        revision: row.revision,
        provider_block_code: row.provider_block_code,
        provider_block_at: row.provider_block_at,
        configured,
        profiles,
    })
}

/// Текущая ревизия и бюджет: для карточек и автоматики, без сетевых вызовов.
pub async fn settings(conn: &mut PgConnection) -> Result<(i64, bool, Option<String>), sqlx::Error> {
    sqlx::query_as(
        "select monthly_budget_kopecks, auto_mode, provider_block_code from cloud_budget where singleton",
    )
    .fetch_one(conn)
    .await
}

/// Значение бюджета и его ревизия: ровно то, что принимает `PUT /api/v1/cloud/budget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsValue {
    pub monthly_budget_kopecks: i64,
    pub auto_mode: bool,
    pub revision: i64,
    /// Израсходовано в текущем месяце: карточка показывает, что новый предел уже превышен.
    pub spent_kopecks: i64,
}

pub async fn settings_value(conn: &mut PgConnection) -> Result<SettingsValue, sqlx::Error> {
    let (monthly_budget_kopecks, auto_mode, revision): (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks, auto_mode, revision from cloud_budget where singleton",
    )
    .fetch_one(&mut *conn)
    .await?;
    let now = Utc::now();
    let spent_kopecks = windows::spent_in_month(&mut *conn, &windows::month_of(now), now).await?;
    Ok(SettingsValue {
        monthly_budget_kopecks,
        auto_mode,
        revision,
        spent_kopecks,
    })
}

/// Настройки под замком единственной строки бюджета: остаток и признак перерасхода
/// считаются по тому же снимку, в котором вставляется окно.
pub async fn lock_settings(
    conn: &mut PgConnection,
) -> Result<(i64, bool, Option<String>), sqlx::Error> {
    sqlx::query_as(
        "select monthly_budget_kopecks, auto_mode, provider_block_code from cloud_budget
          where singleton for update",
    )
    .fetch_one(conn)
    .await
}

/// Остаток бюджета в текущем месяце.
pub async fn remaining_in_month(conn: &mut PgConnection) -> Result<i64, sqlx::Error> {
    let now = Utc::now();
    let month = windows::month_of(now);
    let (budget, _, _): (i64, bool, Option<String>) = settings(conn).await?;
    Ok(budget.saturating_sub(windows::spent_in_month(conn, &month, now).await?))
}

/// Оповещения о 80 % и 100 % бюджета: каждое не чаще одного раза в месяц. Нулевой бюджет
/// не оповещает никогда. Метка месяца фиксируется в той же транзакции, что и строка очереди:
/// сбой пуша не съедает оповещение. Возвращает количество поставленных в очередь пушей.
pub async fn maybe_alert(
    pool: &PgPool,
    now: DateTime<Utc>,
    budget_kopecks: i64,
) -> Result<usize, sqlx::Error> {
    if budget_kopecks <= 0 {
        return Ok(0);
    }
    let month = windows::month_of(now);
    let mut sent = 0;
    // Две фиксированные колонки: динамический SQL здесь не нужен и не разрешён sqlx.
    for (percent, is_80) in [(80_i64, true), (100_i64, false)] {
        let month = month.clone();
        let marked = crate::db::in_tx(pool, move |conn| {
            Box::pin(async move {
                let (budget, mark_80, mark_100): (i64, Option<String>, Option<String>) =
                    sqlx::query_as(
                        "select monthly_budget_kopecks, alert_80_month, alert_100_month
                           from cloud_budget where singleton for update",
                    )
                    .fetch_one(&mut *conn)
                    .await?;
                if budget <= 0 {
                    return Ok::<_, sqlx::Error>(false);
                }
                let current = if is_80 { mark_80 } else { mark_100 };
                if current.as_deref() == Some(month.as_str()) {
                    return Ok(false);
                }
                let spent = windows::spent_in_month(&mut *conn, &month, now).await?;
                if spent.saturating_mul(100) < budget.saturating_mul(percent) {
                    return Ok(false);
                }
                let inserted = crate::notify::enqueue_cloud_alert_in_tx(
                    &mut *conn,
                    &format!("cloud:budget:{percent}:{month}"),
                    &serde_json::json!({
                        "code": format!("budget_{percent}"),
                        "month": month,
                        "percent": percent,
                        "spent_kopecks": spent,
                        "budget_kopecks": budget,
                    }),
                )
                .await?;
                if !inserted {
                    return Ok(false);
                }
                if is_80 {
                    sqlx::query("update cloud_budget set alert_80_month = $1 where singleton")
                        .bind(&month)
                        .execute(&mut *conn)
                        .await?;
                } else {
                    sqlx::query("update cloud_budget set alert_100_month = $1 where singleton")
                        .bind(&month)
                        .execute(&mut *conn)
                        .await?;
                }
                Ok(true)
            })
        })
        .await?;
        if marked {
            sent += 1;
        }
    }
    Ok(sent)
}

/// Отметить или сбросить непрерывную недоступность раннера. `true` значит, что он
/// недоступен или на паузе уже не меньше [`UNAVAILABLE_FOR`]. Свежая доступность сбрасывает
/// период. Пропуск проходов дольше срока свежести наблюдения тоже сбрасывает: время, которое
/// хаб не наблюдал, не доказывает непрерывность.
pub async fn track_unavailable(
    conn: &mut PgConnection,
    machine: Uuid,
    unavailable: bool,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    if !unavailable {
        sqlx::query("delete from cloud_auto_unavailable where machine_id = $1")
            .bind(machine)
            .execute(conn)
            .await?;
        return Ok(false);
    }
    let row: Option<(DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "select since, checked_at from cloud_auto_unavailable where machine_id = $1 for update",
    )
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((since, checked_at)) = row
        && now - checked_at < crate::machines::OBSERVATION_FRESH
    {
        sqlx::query("update cloud_auto_unavailable set checked_at = $2 where machine_id = $1")
            .bind(machine)
            .bind(now)
            .execute(&mut *conn)
            .await?;
        return Ok(now - since >= UNAVAILABLE_FOR);
    }
    // Нет отметки или проход пропустил больше трёх минут: период начинается сейчас.
    sqlx::query(
        "insert into cloud_auto_unavailable (machine_id, since, checked_at)
         values ($1, $2, $2)
         on conflict (machine_id) do update set since = $2, checked_at = $2",
    )
    .bind(machine)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(false)
}

/// Старт хаба: периоды недоступности прошлого запуска не продолжаются.
pub async fn reset_unavailable(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("delete from cloud_auto_unavailable")
        .execute(pool)
        .await?;
    Ok(())
}

/// Раннер недоступен или на паузе: `offline` по наблюдению или выключатель закрыт. `unknown`
/// и `online` недоступностью не считаются. Одно правило и для службы (десять минут подряд), и
/// для расстановки (ждать облако, пока срок копится).
pub async fn runner_is_down(
    conn: &mut PgConnection,
    registry: &crate::session::Registry,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let (availability, _) =
        crate::machines::runner_availability_of(conn, registry, machine, now).await?;
    let paused: bool =
        sqlx::query_scalar("select not accepts_remote_work from machines where id = $1")
            .bind(machine)
            .fetch_one(&mut *conn)
            .await?;
    Ok(availability == RunnerAvailability::Offline || paused)
}

/// Все названные статичные раннеры, которые могли бы взять ожидающую облачную работу,
/// недоступны или на паузе непрерывно [`UNAVAILABLE_FOR`]. `unknown` не считается
/// недоступным и сбрасывает период: без свежего наблюдения недоступность не доказана.
/// Набор раннеров даёт `CloudDemand::static_runners`: тот же, что у расстановки.
pub async fn static_runners_down(
    conn: &mut PgConnection,
    registry: &crate::session::Registry,
    runners: &[Uuid],
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    for machine in runners {
        let down = runner_is_down(conn, registry, *machine, now).await?;
        if !track_unavailable(conn, *machine, down, now).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Ожидающая облачная работа, которую облако возьмёт: сколько минут по оценке, сколько в ней
/// задач под гейт и какие статичные раннеры могли бы взять ту же работу. Считается общим
/// решением расстановки (`place::cloud_demand`): задача под гейт входит, только если
/// расстановка пошлёт её в облако, а не станет ждать занятое место или пойдёт на несущую.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloudDemand {
    pub minutes: i64,
    pub gate_jobs: i64,
    pub static_runners: Vec<Uuid>,
}

impl CloudDemand {
    /// Автоматический режим открывает окно ради этой работы: её не меньше
    /// `MIN_WAITING_MINUTES` или в ней есть хотя бы одна задача под гейт. Гейт короткий
    /// (10–15 минут), но владелец решил, что при недоступном раннере он идёт в облако.
    pub fn opens_window(&self) -> bool {
        self.minutes >= MIN_WAITING_MINUTES || self.gate_jobs > 0
    }

    /// Предел автоматического окна: оценка с запасом, но не выше потолка; для гейта не ниже
    /// `GATE_MIN_CAP_MINUTES`.
    pub fn cap(&self) -> u32 {
        let estimate = u32::try_from(self.minutes.saturating_add(30)).unwrap_or(u32::MAX);
        let estimate = if self.gate_jobs > 0 {
            estimate.max(GATE_MIN_CAP_MINUTES)
        } else {
            estimate
        };
        AUTO_MAX_CAP_MINUTES.min(estimate)
    }
}

/// Сумма минут всей ожидающей облачной работы, гейты тоже. Метки, вид места и названная
/// машина проверяются так же, как при размещении; работа других несущих не считается. Спрос
/// автоматического режима считает `place::cloud_demand`: гейты входят в него по решению
/// расстановки.
pub async fn waiting_cloud_minutes(
    conn: &mut PgConnection,
    config: &CloudConfig,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select coalesce(sum(expected_minutes), 0)::bigint from jobs
          where state = 'waiting_runner' and carrier_id = $1 and labels <@ $2
            and 'cloud' = any(placement)
            and (requested_machine_id is null
                 or requested_machine_id = (select cloud_machine_id from cloud_budget
                                              where singleton))",
    )
    .bind(config.carrier_machine_id)
    .bind(&config.labels)
    .fetch_one(conn)
    .await
}

/// Настройки владельца разрешают автоматическое окно: режим включён, бюджет положителен,
/// провайдер не блокирует, резерв помещается в остаток.
pub fn auto_allowed(
    auto_mode: bool,
    budget_kopecks: i64,
    block: Option<&str>,
    reservation_fits: bool,
) -> bool {
    auto_mode && budget_kopecks > 0 && block.is_none() && reservation_fits
}

/// Пауза после неудачного автоматического окна ещё идёт.
pub fn backoff_holds(backoff: Option<&AutoBackoff>, now: DateTime<Utc>) -> bool {
    backoff.is_some_and(|backoff| now < backoff.retry_at)
}

/// Снимок облачного профиля для расстановки: см. `0161_cloud_quote.sql`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    pub carrier: Uuid,
    pub rank: i32,
    pub labels: Vec<String>,
    /// Самая дорогая ставка часа по профилям; `None`, пока цену не удалось получить.
    pub hourly_kopecks: Option<i64>,
    pub drain_grace_minutes: u64,
    pub teardown_margin_minutes: u64,
}

/// Положить снимок: время берётся из часов базы, как и при чтении.
pub async fn publish_quote(conn: &mut PgConnection, quote: &Quote) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update cloud_budget
            set quote_carrier = $1, quote_rank = $2, quote_labels = $3, quote_hourly_kopecks = $4,
                quote_drain_minutes = $5, quote_teardown_minutes = $6,
                quote_at = clock_timestamp()
          where singleton",
    )
    .bind(quote.carrier)
    .bind(quote.rank)
    .bind(&quote.labels)
    .bind(quote.hourly_kopecks)
    .bind(i64::try_from(quote.drain_grace_minutes).unwrap_or(i64::MAX))
    .bind(i64::try_from(quote.teardown_margin_minutes).unwrap_or(i64::MAX))
    .execute(conn)
    .await?;
    Ok(())
}

/// Первая пауза автоматического режима после окна, которое само закончилось, не став готовым.
pub const AUTO_RETRY_BASE: TimeDelta = TimeDelta::minutes(30);
/// Потолок паузы: при постоянной причине неготовности остаётся одна попытка в сутки.
pub const AUTO_RETRY_MAX: TimeDelta = TimeDelta::hours(24);
/// Окна старше этого срока в серию неудач не входят.
const AUTO_FAILURE_MEMORY: TimeDelta = TimeDelta::days(7);
/// Столько последних законченных окон просматривается ради серии.
const AUTO_FAILURE_SCAN: i64 = 32;

/// Пауза перед следующим автоматическим окном после `failures` неудач подряд: каждая
/// следующая вдвое длиннее, до потолка.
pub fn auto_retry_delay(failures: u32) -> TimeDelta {
    let doublings = failures.saturating_sub(1).min(8);
    (AUTO_RETRY_BASE * 2_i32.pow(doublings)).min(AUTO_RETRY_MAX)
}

/// Серия автоматических окон, которые закончились сами, не дождавшись готового раннера.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoBackoff {
    /// Последнее неудачное окно серии.
    pub window_id: Uuid,
    pub name: String,
    /// Чем оно закончилось: причина сноса или ошибка создания.
    pub reason: String,
    pub failures: u32,
    /// Раньше этого момента автоматический режим новое окно не создаёт.
    pub retry_at: DateTime<Utc>,
}

/// Память автоматического режима о неудаче живёт в самих окнах. Серию составляют последние
/// автоматические окна без `ready_at`; её обрывает окно, которое стало готовым, от кого бы
/// оно ни было: значит, машины снова поднимаются. Окно, которое удалил владелец, неудачей не
/// считается. Без такой памяти постоянная причина неготовности (не проходит SSH несущей,
/// сломан образ, отказ создания) сменяла бы окно окном на каждом проходе, пока есть бюджет.
pub async fn auto_backoff(
    conn: &mut PgConnection,
    now: DateTime<Utc>,
) -> Result<Option<AutoBackoff>, sqlx::Error> {
    type Row = (Uuid, String, String, bool, bool, DateTime<Utc>, String);
    let rows: Vec<Row> = sqlx::query_as(
        "select id, name, trigger, ready_at is not null,
                delete_reason is not distinct from $3
                  or (state = 'failed' and last_error is not distinct from 'canceled'),
                coalesce(delete_confirmed_at, delete_requested_at, create_called_at, created_at),
                coalesce(delete_reason, last_error, state)
           from cloud_windows
          where state <> all($1) and created_at >= $2
          order by created_at desc
          limit $4",
    )
    .bind(windows::billing_states())
    .bind(now - AUTO_FAILURE_MEMORY)
    .bind(windows::REASON_OWNER)
    .bind(AUTO_FAILURE_SCAN)
    .fetch_all(conn)
    .await?;
    let mut failures = 0_u32;
    let mut last: Option<(Uuid, String, String, DateTime<Utc>)> = None;
    for (id, name, trigger, ready, by_owner, ended_at, reason) in rows {
        if ready {
            break;
        }
        if trigger != windows::Trigger::Auto.as_str() || by_owner {
            continue;
        }
        failures += 1;
        last.get_or_insert((id, name, reason, ended_at));
    }
    Ok(last.map(|(window_id, name, reason, ended_at)| AutoBackoff {
        window_id,
        name,
        reason,
        failures,
        retry_at: ended_at + auto_retry_delay(failures),
    }))
}

/// Живое окно уже есть?
pub async fn has_live_window(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select exists(select 1 from cloud_windows where state = any($1))")
        .bind(windows::live_states())
        .fetch_one(conn)
        .await
}

/// Свежий снимок облачного профиля несущей. Старше `OBSERVATION_FRESH` — нет снимка: служба
/// остановилась, облако убрали из настройки или провайдер не отвечает, окно не откроется.
pub async fn fresh_quote(
    conn: &mut PgConnection,
    carrier: Uuid,
) -> Result<Option<Quote>, sqlx::Error> {
    type Row = (Uuid, i32, Vec<String>, Option<i64>, i64, i64);
    let row: Option<Row> = sqlx::query_as(
        "select quote_carrier, quote_rank, quote_labels, quote_hourly_kopecks,
                quote_drain_minutes, quote_teardown_minutes
           from cloud_budget
          where singleton and quote_carrier = $1
            and quote_at > clock_timestamp() - make_interval(secs => $2)",
    )
    .bind(carrier)
    .bind(crate::machines::OBSERVATION_FRESH.num_seconds() as f64)
    .fetch_optional(conn)
    .await?;
    Ok(
        row.map(|(carrier, rank, labels, hourly, drain, teardown)| Quote {
            carrier,
            rank,
            labels,
            hourly_kopecks: hourly,
            drain_grace_minutes: u64::try_from(drain).unwrap_or(0),
            teardown_margin_minutes: u64::try_from(teardown).unwrap_or(0),
        }),
    )
}

/// Окно уже создано и ещё не готово: облачный раннер на подходе.
pub async fn has_window_coming(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select exists(select 1 from cloud_windows where state = any($1))")
        .bind(windows::coming_states())
        .fetch_one(conn)
        .await
}

/// Поздний снос закрытого окна ещё идёт: новое окно не создаётся.
pub async fn has_late_cleanup(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select exists(select 1 from cloud_windows where state = 'late_cleanup')")
        .fetch_one(conn)
        .await
}

/// Ничто не мешает создать окно: нет живого окна, открытой карточки и позднего сноса. Те же
/// отказы, что у `create_in_tx` и карточки (`LiveWindowExists`, `LateCleanup`, `OpenCard`).
pub async fn auto_start_clear(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    Ok(!has_live_window(conn).await?
        && !has_open_card(conn).await?
        && !has_late_cleanup(conn).await?)
}

/// Настройки и деньги позволяют автоматическое окно ради этого спроса: он открывает окно,
/// цена известна, режим включён, бюджет и резерв позволяют, блока и паузы после неудачи нет.
/// Служба проверяет те же предикаты (`auto_allowed`, `backoff_holds`, `CloudDemand`) на своих
/// значениях; недоступность статичных раннеров и препятствия `auto_start_clear` — отдельно.
pub async fn auto_start_allowed(
    conn: &mut PgConnection,
    quote: &Quote,
    demand: &CloudDemand,
) -> Result<bool, sqlx::Error> {
    if !demand.opens_window() {
        return Ok(false);
    }
    let Some(hourly) = quote.hourly_kopecks else {
        return Ok(false);
    };
    let Ok(reservation) = windows::reservation_for_terms(
        hourly,
        demand.cap(),
        quote.drain_grace_minutes,
        quote.teardown_margin_minutes,
    ) else {
        return Ok(false);
    };
    let (budget_kopecks, auto_mode, block) = settings(conn).await?;
    let fits = reservation <= remaining_in_month(conn).await?;
    if !auto_allowed(auto_mode, budget_kopecks, block.as_deref(), fits) {
        return Ok(false);
    }
    let now = Utc::now();
    Ok(!backoff_holds(auto_backoff(conn, now).await?.as_ref(), now))
}

/// Открытая карточка облачного окна уже есть?
pub async fn has_open_card(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from requests
           where kind = 'cloud_window' and state in ('open', 'decision_saved'))",
    )
    .fetch_one(conn)
    .await
}

/// Признак эпизода ожидающей работы: карточка хаба выдаётся один раз, пока очередь не пуста.
pub async fn episode_active(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select active from cloud_auto_episode where singleton")
        .fetch_one(conn)
        .await
}

pub async fn episode_start(conn: &mut PgConnection, card: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("update cloud_auto_episode set active = true, card_id = $1 where singleton")
        .bind(card)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn episode_end(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("update cloud_auto_episode set active = false, card_id = null where singleton")
        .execute(&mut *conn)
        .await?;
    // Очередь опустела: карточка хаба больше не актуальна. Иначе она блокировала бы
    // выдачу новой карточки при следующем наполнении очереди.
    sqlx::query(
        "update requests set state = 'closed_without_decision', updated_at = clock_timestamp()
          where kind = 'cloud_window' and state = 'open'
            and request_payload->>'source' = 'hub'",
    )
    .execute(conn)
    .await?;
    Ok(())
}
