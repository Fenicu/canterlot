//! Как PWA показывает лимиты на главном экране: вид, порядок, скрытые подписки и пометки.
//! Хранится отдельно от `limit_settings`: сброс порогов удаляет их строку целиком и показ
//! задевать не должен.

use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::subscription_registry::SUBSCRIPTIONS;

/// Наибольший срок пометки об оплате, дней.
pub const MAX_PAYMENT_DAYS: u8 = 31;
/// Наибольший срок пометки о входе, дней.
pub const MAX_LOGIN_DAYS: u8 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitDisplayMode {
    Icons,
    Line,
    Cards,
    Hidden,
}

impl LimitDisplayMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Icons => "icons",
            Self::Line => "line",
            Self::Cards => "cards",
            Self::Hidden => "hidden",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "icons" => Some(Self::Icons),
            "line" => Some(Self::Line),
            "cards" => Some(Self::Cards),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }
}

/// Пометка, которая появляется за `days` дней до события.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitDaysNote {
    pub enabled: bool,
    pub days: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitToggleNote {
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitDisplayNotes {
    pub payment: LimitDaysNote,
    pub login: LimitDaysNote,
    pub credits: LimitToggleNote,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitDisplay {
    pub view: LimitDisplayMode,
    /// Идентификаторы подписок из `GET /api/v1/subscriptions` в порядке показа.
    pub order: Vec<String>,
    pub hidden: Vec<String>,
    pub notes: LimitDisplayNotes,
}

impl Default for LimitDisplay {
    fn default() -> Self {
        Self {
            view: LimitDisplayMode::Icons,
            order: SUBSCRIPTIONS.iter().map(|s| s.id.to_owned()).collect(),
            hidden: Vec::new(),
            notes: LimitDisplayNotes {
                payment: LimitDaysNote {
                    enabled: true,
                    days: 3,
                },
                login: LimitDaysNote {
                    enabled: true,
                    days: 7,
                },
                credits: LimitToggleNote { enabled: false },
            },
        }
    }
}

fn known(id: &str) -> bool {
    SUBSCRIPTIONS.iter().any(|s| s.id == id)
}

/// Известные идентификаторы без повторов, порядок первых вхождений сохраняется.
fn distinct_known(ids: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for id in ids {
        if known(&id) && !result.contains(&id) {
            result.push(id);
        }
    }
    result
}

impl LimitDisplay {
    /// Первое поле запроса, не прошедшее проверку.
    pub fn invalid_field(&self) -> Option<&'static str> {
        if !self.order.iter().all(|id| known(id)) {
            Some("order")
        } else if !self.hidden.iter().all(|id| known(id)) {
            Some("hidden")
        } else if !(1..=MAX_PAYMENT_DAYS).contains(&self.notes.payment.days) {
            Some("notes.payment.days")
        } else if !(1..=MAX_LOGIN_DAYS).contains(&self.notes.login.days) {
            Some("notes.login.days")
        } else {
            None
        }
    }

    /// Состав реестра меняется между выпусками: лишнее убирается, новое встаёт в конец.
    pub fn normalised(mut self) -> Self {
        self.order = distinct_known(self.order);
        for subscription in &SUBSCRIPTIONS {
            if !self.order.iter().any(|id| id == subscription.id) {
                self.order.push(subscription.id.to_owned());
            }
        }
        self.hidden = distinct_known(self.hidden);
        self
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    view: String,
    order_ids: Vec<String>,
    hidden: Vec<String>,
    payment_enabled: bool,
    payment_days: i16,
    login_enabled: bool,
    login_days: i16,
    credits_enabled: bool,
}

fn decode_error() -> sqlx::Error {
    sqlx::Error::Decode("invalid limit display".into())
}

/// Действующие настройки: сохранённая строка или умолчания.
pub async fn view(conn: &mut PgConnection, owner_id: Uuid) -> Result<LimitDisplay, sqlx::Error> {
    let row: Option<Row> = sqlx::query_as(
        "select view, order_ids, hidden, payment_enabled, payment_days,
                login_enabled, login_days, credits_enabled
           from limit_display where owner_id=$1",
    )
    .bind(owner_id)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(LimitDisplay::default());
    };
    Ok(LimitDisplay {
        view: LimitDisplayMode::parse(&row.view).ok_or_else(decode_error)?,
        order: row.order_ids,
        hidden: row.hidden,
        notes: LimitDisplayNotes {
            payment: LimitDaysNote {
                enabled: row.payment_enabled,
                days: u8::try_from(row.payment_days).map_err(|_| decode_error())?,
            },
            login: LimitDaysNote {
                enabled: row.login_enabled,
                days: u8::try_from(row.login_days).map_err(|_| decode_error())?,
            },
            credits: LimitToggleNote {
                enabled: row.credits_enabled,
            },
        },
    }
    .normalised())
}

/// Сохраняет проверенные настройки в нормализованном виде.
pub async fn replace(
    conn: &mut PgConnection,
    owner_id: Uuid,
    display: LimitDisplay,
) -> Result<(), sqlx::Error> {
    let display = display.normalised();
    sqlx::query(
        "insert into limit_display(owner_id, view, order_ids, hidden, payment_enabled,
                                   payment_days, login_enabled, login_days, credits_enabled,
                                   updated_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,clock_timestamp())
         on conflict(owner_id) do update set
           view=excluded.view,
           order_ids=excluded.order_ids,
           hidden=excluded.hidden,
           payment_enabled=excluded.payment_enabled,
           payment_days=excluded.payment_days,
           login_enabled=excluded.login_enabled,
           login_days=excluded.login_days,
           credits_enabled=excluded.credits_enabled,
           updated_at=excluded.updated_at",
    )
    .bind(owner_id)
    .bind(display.view.as_str())
    .bind(&display.order)
    .bind(&display.hidden)
    .bind(display.notes.payment.enabled)
    .bind(i16::from(display.notes.payment.days))
    .bind(display.notes.login.enabled)
    .bind(i16::from(display.notes.login.days))
    .bind(display.notes.credits.enabled)
    .execute(conn)
    .await?;
    Ok(())
}
