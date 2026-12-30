//! Оплата подписок провайдеров: день месяца, который владелец вводит сам, ближайшая дата
//! оплаты и напоминания пушем за три дня и в сам день.
//!
//! Провайдеры дату списания не отдают. Дни считаются в часовом поясе пушей
//! (`[notify.gotify].timezone`, строка `push_settings`), без неё — в UTC: тот же пояс
//! стоит в тексте остальных пушей, и дата в PWA совпадает с датой напоминания.
//! Дата оплаты считается только здесь; PWA берёт готовые `next_payment_on` и `days_left`.

use crate::subscription_registry::{BILLING_COUNT, billing_pairs};
use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

/// Провайдеры с подпиской и имя подписки в пуше и в PWA; источник — реестр подписок.
pub const PROVIDERS: [(&str, &str); BILLING_COUNT] = billing_pairs();

/// За сколько дней до оплаты приходит первое напоминание.
pub const REMIND_BEFORE_DAYS: i64 = 3;

/// Раньше этого часа по поясу пушей напоминание не шлётся: у пушей нет тихих часов, а оплата не срочная.
pub const REMIND_FROM_HOUR: u32 = 10;

/// Вид напоминания: заранее или в сам день.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Before,
    Due,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::Due => "due",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "before" => Some(Self::Before),
            "due" => Some(Self::Due),
            _ => None,
        }
    }
}

pub fn label(provider: &str) -> Option<&'static str> {
    PROVIDERS
        .iter()
        .find(|(id, _)| *id == provider)
        .map(|(_, label)| *label)
}

fn month_last_day(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|first| first.pred_opt())
        .map_or(28, |last| last.day())
}

/// День оплаты в месяце: 29–31 в коротком месяце — его последний день.
fn payment_in(year: i32, month: u32, pay_day: u8) -> NaiveDate {
    let day = u32::from(pay_day.clamp(1, 31)).min(month_last_day(year, month));
    NaiveDate::from_ymd_opt(year, month, day).expect("day within month")
}

/// Ближайшая дата оплаты, начиная с `today` включительно.
pub fn next_payment(today: NaiveDate, pay_day: u8) -> NaiveDate {
    let this_month = payment_in(today.year(), today.month(), pay_day);
    if this_month >= today {
        return this_month;
    }
    let (year, month) = if today.month() == 12 {
        (today.year() + 1, 1)
    } else {
        (today.year(), today.month() + 1)
    };
    payment_in(year, month, pay_day)
}

const MONTHS: [&str; 12] = [
    "января",
    "февраля",
    "марта",
    "апреля",
    "мая",
    "июня",
    "июля",
    "августа",
    "сентября",
    "октября",
    "ноября",
    "декабря",
];

/// «5 декабря».
pub fn day_month(date: NaiveDate) -> String {
    format!("{} {}", date.day(), MONTHS[date.month0() as usize])
}

/// Текст напоминания. `None` — провайдер неизвестен.
pub fn reminder_body(provider: &str, stage: Stage, payment_on: NaiveDate) -> Option<String> {
    let label = label(provider)?;
    Some(match stage {
        Stage::Before => format!("Через 3 дня оплата {label} ({})", day_month(payment_on)),
        Stage::Due => format!("Сегодня оплата {label}"),
    })
}

/// Пояс пушей или UTC. Неизвестное имя не валит настройку: `configure` его не пропускает.
pub async fn timezone(conn: &mut PgConnection) -> Result<Tz, sqlx::Error> {
    let name: Option<String> = sqlx::query_scalar("select timezone from push_settings")
        .fetch_optional(conn)
        .await?;
    Ok(name.and_then(|name| name.parse().ok()).unwrap_or(Tz::UTC))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProviderBilling {
    /// `claude`, `codex`, `opencode` или `kimi`.
    pub provider: String,
    /// Имя подписки: «Claude Max», «ChatGPT», «OpenCode Go», «Kimi».
    pub label: String,
    /// День месяца 1..31; `null` — не задан. 29–31 в коротком месяце — последний день.
    pub pay_day: Option<u8>,
    /// Ближайшая дата оплаты в поясе `timezone`, начиная с сегодняшней.
    pub next_payment_on: Option<NaiveDate>,
    /// Дней до оплаты: `0` — сегодня.
    pub days_left: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProviderBillingView {
    /// Пояс, в котором считаются дни (IANA).
    pub timezone: String,
    /// Сегодняшняя дата в этом поясе.
    pub today: NaiveDate,
    /// Все четыре провайдера в постоянном порядке.
    pub providers: Vec<ProviderBilling>,
}

pub async fn view(
    conn: &mut PgConnection,
    owner_id: Uuid,
    now: DateTime<Utc>,
) -> Result<ProviderBillingView, sqlx::Error> {
    let tz = timezone(&mut *conn).await?;
    let today = now.with_timezone(&tz).date_naive();
    let rows: Vec<(String, i16)> =
        sqlx::query_as("select provider,pay_day from provider_billing where owner_id=$1")
            .bind(owner_id)
            .fetch_all(&mut *conn)
            .await?;
    let providers = PROVIDERS
        .iter()
        .map(|(provider, label)| {
            let pay_day = rows
                .iter()
                .find(|(id, _)| id == provider)
                .and_then(|(_, day)| u8::try_from(*day).ok());
            let next = pay_day.map(|day| next_payment(today, day));
            ProviderBilling {
                provider: (*provider).to_owned(),
                label: (*label).to_owned(),
                pay_day,
                next_payment_on: next,
                days_left: next.map(|next| (next - today).num_days()),
            }
        })
        .collect();
    Ok(ProviderBillingView {
        timezone: tz.name().to_owned(),
        today,
        providers,
    })
}

/// Проверка ввода владельца: известный провайдер и день 1..31 или `None`.
pub fn valid(provider: &str, pay_day: Option<i32>) -> bool {
    label(provider).is_some() && pay_day.is_none_or(|day| (1..=31).contains(&day))
}

/// `None` очищает день. Смена дня отметки не трогает: они хранят дату оплаты, и
/// напоминание о новой дате придёт, а о старой не повторится.
pub async fn replace_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    pay_day: Option<i32>,
) -> Result<(), sqlx::Error> {
    crate::conversations::lock_owner(conn, owner_id).await?;
    if !valid(provider, pay_day) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid provider billing".into(),
        ));
    }
    match pay_day {
        Some(day) => {
            sqlx::query(
                "insert into provider_billing(owner_id,provider,pay_day) values($1,$2,$3)
                 on conflict(owner_id,provider) do update
                   set pay_day=excluded.pay_day,updated_at=clock_timestamp()",
            )
            .bind(owner_id)
            .bind(provider)
            .bind(i16::try_from(day).expect("validated day"))
            .execute(conn)
            .await?;
        }
        None => {
            sqlx::query("delete from provider_billing where owner_id=$1 and provider=$2")
                .bind(owner_id)
                .bind(provider)
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

/// Строка прохода: владелец, провайдер, день и отметки отправленных напоминаний.
type BillingRow = (Uuid, String, i16, Option<NaiveDate>, Option<NaiveDate>);

/// Проход напоминаний: за три дня и в день оплаты, по одному пушу на дату оплаты и вид,
/// не раньше `REMIND_FROM_HOUR` по местному времени.
/// Отметка в строке настройки держит повтор и после уборки очереди пушей; уникальный
/// ключ пуша — внутри одной транзакции прохода. Без `[notify.gotify]` отметки нет:
/// включённые в тот же день пуши ещё скажут об оплате.
pub async fn reminder_sweep(pool: &PgPool, now: DateTime<Utc>) -> Result<usize, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let tz = timezone(&mut conn).await?;
    let local = now.with_timezone(&tz);
    if local.hour() < REMIND_FROM_HOUR {
        return Ok(0);
    }
    let today = local.date_naive();
    let rows: Vec<BillingRow> = sqlx::query_as(
        "select owner_id,provider,pay_day,warned_before_on,warned_due_on from provider_billing
          order by owner_id,provider",
    )
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    let mut queued = 0;
    for (owner_id, provider, pay_day, warned_before, warned_due) in rows {
        let Ok(pay_day) = u8::try_from(pay_day) else {
            continue;
        };
        let payment_on = next_payment(today, pay_day);
        let (stage, warned) = match (payment_on - today).num_days() {
            REMIND_BEFORE_DAYS => (Stage::Before, warned_before),
            0 => (Stage::Due, warned_due),
            _ => continue,
        };
        if warned == Some(payment_on) {
            continue;
        }
        if remind(pool, owner_id, &provider, pay_day, stage, payment_on).await? {
            queued += 1;
        }
    }
    Ok(queued)
}

async fn remind(
    pool: &PgPool,
    owner_id: Uuid,
    provider: &str,
    pay_day: u8,
    stage: Stage,
    payment_on: NaiveDate,
) -> Result<bool, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let key = format!(
        "{}:{owner_id}:{provider}:{payment_on}:{}",
        crate::notify::KIND_BILLING_REMINDER,
        stage.as_str()
    );
    let payload = json!({
        "owner_id": owner_id,
        "provider": provider,
        "stage": stage.as_str(),
        "payment_on": payment_on,
    });
    let inserted = crate::notify::enqueue_billing_reminder_in_tx(&mut tx, &key, &payload).await?;
    let column = match stage {
        Stage::Before => "warned_before_on",
        Stage::Due => "warned_due_on",
    };
    // Пуши выключены (строки нет): отметку не ставим.
    let marked = sqlx::query(sqlx::AssertSqlSafe(format!(
        "update provider_billing set {column}=$4
          where owner_id=$1 and provider=$2 and pay_day=$3
            and exists(select 1 from owner_pushes where dedupe_key=$5)"
    )))
    .bind(owner_id)
    .bind(provider)
    .bind(i16::from(pay_day))
    .bind(payment_on)
    .bind(&key)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    Ok(inserted && marked)
}
